//! Wasm surface. Hand-rolled exports (no wasm-bindgen): the JS glue
//! (js/facetful/core.js) speaks pointers + handles, keeping the binary
//! inside budget. JS copies the .facetful bytes into an `alloc`'d buffer and
//! calls `table_open` (which takes ownership), or streams them in
//! (`load_*`); queries go in as SQL and results come back as column buffers
//! JS views zero-copy. One boundary call per operation, per the design doc.

use facetful_engine::format::read::ReadAt;
use facetful_engine::format::FormatError;
use facetful_engine::Table;
use std::mem;

// The module's imports. The first: a synchronous positional read served by the JS
// worker over an OPFS sync access handle. Offset travels as f64 (exact to
// 2^53) to keep BigInt out of the boundary.
#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "env")]
extern "C" {
    fn opfs_read(file_id: u32, offset: f64, len: u32, dest: *mut u8) -> i32;
    /// The second import (design.sv d49): evaluate user-defined function `id`
    /// over `len` rows. `args` points at `argc` lane descriptors and `out` at
    /// one more for the result (layout: `udf::DESC_WORDS` u32s each, see
    /// `WasmHost`). Returns 0, or -n with an n-byte error message the JS side
    /// allocated (its pointer in the out descriptor's ERR field).
    fn udf_call(id: u32, argc: u32, args: *const u32, out: *mut u32, len: u32) -> i32;
    /// Date.now(): what SQL's 'now' means
    fn now_ms() -> f64;
}

/// The engine's clock is the page's.
#[cfg_attr(feature = "small", optimize(size))]
fn clock() -> i64 {
    unsafe { now_ms() as i64 }
}

/// Natively, the system clock.
#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(feature = "small", optimize(size))]
unsafe fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// Native builds (tests, CLI linkage) never call these; stubs keep them linking.
#[cfg(not(target_arch = "wasm32"))]
#[allow(unused)]
#[cfg_attr(feature = "small", optimize(size))]
unsafe fn opfs_read(_file_id: u32, _offset: f64, _len: u32, _dest: *mut u8) -> i32 {
    -1
}
#[cfg(not(target_arch = "wasm32"))]
#[allow(unused)]
#[cfg_attr(feature = "small", optimize(size))]
unsafe fn udf_call(_id: u32, _argc: u32, _args: *const u32, _out: *mut u32, _len: u32) -> i32 {
    -1
}

// ---------------- user-defined functions ----------------
//
// Lane descriptor, 8 u32 words:
//   0 KIND   udf::Kind as u8        4 AUX    text: u32 offsets ptr (len+1)
//   1 LEN    values in the lane     5 VALID  validity bitmap ptr, 0 = all valid
//   2 FLAGS  bit0 = broadcast       6 BYTES  text: byte length of DATA
//   3 DATA   f64 lane / u8 bools /  7 ERR    out only: JS-allocated error text
//            text bytes ptr
// Numbers (ints, days, ms) travel as f64, like the rest of the boundary. For a
// text OUTPUT the engine allocates the offsets; JS allocates the bytes with
// `alloc`, writes their ptr in DATA and length in BYTES, and the host frees it.
const DESC_WORDS: usize = 8;

struct WasmHost;

impl facetful_engine::udf::Host for WasmHost {
    #[cfg_attr(feature = "small", optimize(size))]
    fn call(
        &mut self,
        id: u32,
        args: &[facetful_engine::udf::Arg],
        len: usize,
        out: &mut facetful_engine::udf::Output,
    ) -> Result<(), String> {
        use facetful_engine::udf::{Lane, Out};
        let mut desc = vec![0u32; (args.len() + 1) * DESC_WORDS];
        for (i, a) in args.iter().enumerate() {
            let d = &mut desc[i * DESC_WORDS..(i + 1) * DESC_WORDS];
            d[0] = a.kind as u32;
            d[2] = a.broadcast as u32;
            match &a.lane {
                Lane::Num(v) => {
                    d[1] = v.len() as u32;
                    d[3] = v.as_ptr() as u32;
                }
                Lane::Bool(v) => {
                    d[1] = v.len() as u32;
                    d[3] = v.as_ptr() as u32;
                }
                Lane::Text { offsets, bytes } => {
                    d[1] = (offsets.len() - 1) as u32;
                    d[3] = bytes.as_ptr() as u32;
                    d[4] = offsets.as_ptr() as u32;
                    d[6] = bytes.len() as u32;
                }
            }
            d[5] = a.valid.map_or(0, |v| v.as_ptr() as u32);
        }
        let o = args.len() * DESC_WORDS;
        desc[o] = out.kind as u32;
        desc[o + 1] = len as u32;
        desc[o + 5] = out.valid.as_ptr() as u32;
        match &mut out.out {
            Out::Num(v) => desc[o + 3] = v.as_mut_ptr() as u32,
            Out::Bool(v) => desc[o + 3] = v.as_mut_ptr() as u32,
            Out::Text { offsets, .. } => desc[o + 4] = offsets.as_mut_ptr() as u32,
        }
        let rc = unsafe { udf_call(id, args.len() as u32, desc.as_ptr(), desc[o..].as_mut_ptr(), len as u32) };
        if rc < 0 {
            let n = (-rc) as usize;
            let p = desc[o + 7] as *mut u8;
            let msg = if p.is_null() || n == 0 {
                "user function failed".to_string()
            } else {
                let m = unsafe { String::from_utf8_lossy(core::slice::from_raw_parts(p, n)).into_owned() };
                dealloc(p, n);
                m
            };
            return Err(msg);
        }
        if let Out::Text { bytes, .. } = &mut out.out {
            let (p, n) = (desc[o + 3] as *mut u8, desc[o + 6] as usize);
            if !p.is_null() && n > 0 {
                bytes.extend_from_slice(unsafe { core::slice::from_raw_parts(p, n) });
                dealloc(p, n);
            }
        }
        Ok(())
    }
}

static mut UDF_ERROR: Option<String> = None;

/// Declare a user-defined function: `params` is `argc` kind bytes (6 = any
/// type), `ret` a kind, `flags` bit0 = strict (NULL in → NULL out), bit1 =
/// variadic, bits 2.. = how many trailing parameters are optional. Returns
/// the function id (≥ 1), or 0 with the reason in `udf_error`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn udf_register(
    name_ptr: *const u8,
    name_len: usize,
    params_ptr: *const u8,
    argc: usize,
    ret: u32,
    flags: u32,
) -> u32 {
    use facetful_engine::udf::{self, Kind};
    let name = unsafe { core::slice::from_raw_parts(name_ptr, name_len) };
    let params = unsafe { core::slice::from_raw_parts(params_ptr, argc) };
    let result = (|| {
        let name = core::str::from_utf8(name).map_err(|_| "name is not UTF-8".to_string())?;
        let params: Vec<_> = params
            .iter()
            .map(|&k| {
                if k == 6 {
                    return Ok(facetful_engine::sql::binder::Ty::Null);
                }
                Kind::from_u8(k).map(|k| k.ty()).ok_or_else(|| format!("unknown parameter kind {k}"))
            })
            .collect::<Result<_, _>>()?;
        let ret = Kind::from_u8(ret as u8).ok_or_else(|| format!("unknown return kind {ret}"))?.ty();
        udf::set_host(Box::new(WasmHost));
        udf::register(name, &params, ret, flags & 1 != 0, flags & 2 != 0, (flags >> 2) as usize)
    })();
    match result {
        Ok(id) => id,
        Err(e) => {
            unsafe { *core::ptr::addr_of_mut!(UDF_ERROR) = Some(e) };
            0
        }
    }
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn udf_unregister(name_ptr: *const u8, name_len: usize) -> u32 {
    let name = unsafe { core::slice::from_raw_parts(name_ptr, name_len) };
    core::str::from_utf8(name).is_ok_and(facetful_engine::udf::unregister) as u32
}

/// The last `udf_register` failure, copied into `out` (returns bytes written).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn udf_error(out: *mut u8, cap: usize) -> u32 {
    let msg = unsafe { (*core::ptr::addr_of_mut!(UDF_ERROR)).take() }.unwrap_or_default();
    let n = msg.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(msg.as_ptr(), out, n) };
    n as u32
}

pub enum Src {
    Mem(Vec<u8>),
    Opfs { file_id: u32, len: u64 },
}

impl ReadAt for Src {
    #[cfg_attr(feature = "small", optimize(size))]
    fn from_memory(bytes: Vec<u8>) -> Option<Self> {
        Some(Src::Mem(bytes))
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn memory_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Src::Mem(v) => Some(v),
            Src::Opfs { .. } => None,
        }
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn len(&self) -> u64 {
        match self {
            Src::Mem(v) => v.len() as u64,
            Src::Opfs { len, .. } => *len,
        }
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn read_ref(&self, offset: u64, len: usize) -> Option<&[u8]> {
        match self {
            Src::Mem(v) => v.read_ref(offset, len),
            Src::Opfs { .. } => None,
        }
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), FormatError> {
        match self {
            Src::Mem(v) => v.as_slice().read_at(offset, buf),
            Src::Opfs { file_id, .. } => {
                let n = unsafe {
                    opfs_read(*file_id, offset as f64, buf.len() as u32, buf.as_mut_ptr())
                };
                if n as usize == buf.len() {
                    Ok(())
                } else {
                    Err(FormatError::Io("opfs read failed or short"))
                }
            }
        }
    }
}

type T = Table<Src>;

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn alloc(n: usize) -> *mut u8 {
    let mut v: Vec<u8> = Vec::with_capacity(n);
    let p = v.as_mut_ptr();
    mem::forget(v);
    p
}

/// Free a buffer from `alloc` (the compile path marshals whole columns in,
/// too much to leak like the small argument scratch buffers).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn dealloc(p: *mut u8, n: usize) {
    drop(unsafe { Vec::from_raw_parts(p, 0, n) });
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn format_version() -> u32 {
    facetful_engine::format::VERSION as u32
}

/// Takes ownership of an `alloc`'d buffer holding a whole .facetful file,
/// packed or not. Returns a table handle, or 0 on parse failure.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_open(ptr: *mut u8, len: usize) -> usize {
    let bytes = unsafe { Vec::from_raw_parts(ptr, len, len) };
    match Table::open(Src::Mem(bytes)) {
        Ok(t) => Box::into_raw(Box::new(t)) as usize,
        Err(_) => 0,
    }
}

/// Open a table backed by an OPFS file the JS side registered under `file_id`.
/// Metadata (header, dictionaries, footer) is read through `opfs_read`; column
/// segments load on demand into the byte-budgeted LRU cache.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_open_opfs(file_id: u32, file_len: f64, cache_budget: f64) -> usize {
    match Table::open(Src::Opfs { file_id, len: file_len as u64 }) {
        Ok(mut t) => {
            if cache_budget > 0.0 {
                t.set_cache_budget(cache_budget as usize);
            }
            Box::into_raw(Box::new(t)) as usize
        }
        Err(_) => 0,
    }
}

/// Open an image while it downloads (`facetful_engine::load`): bytes are
/// pushed as they arrive, the word index can be built a row group at a time
/// meanwhile, `load_finish` turns it into a table. `expected_len` (0 when
/// unknown) sizes the buffer once.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_begin(expected_len: f64) -> usize {
    Box::into_raw(Box::new(facetful_engine::load::TableLoad::<Src>::new(expected_len as usize))) as usize
}

/// Append bytes. 0 ok, -1 not a .facetful image.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_push(h: usize, ptr: *const u8, len: usize) -> i32 {
    let l = unsafe { &mut *(h as *mut facetful_engine::load::TableLoad<Src>) };
    let chunk = unsafe { core::slice::from_raw_parts(ptr, len) };
    if l.push(chunk).is_ok() { 0 } else { -1 }
}

/// Whether the image is arriving packed (`format::packed`): 1 or 0, known
/// once 10 bytes are in. The bytes to keep for a later visit are then the
/// unpacked ones (`load_image_ptr`, `load_image_len`), not those pushed.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_packed(h: usize) -> u32 {
    let l = unsafe { &*(h as *const facetful_engine::load::TableLoad<Src>) };
    l.packed() as u32
}

/// The image so far, unpacked when it arrives packed. It only grows: the
/// bytes before an earlier `load_image_len` do not change, but the pointer
/// may, so both are read again after every `load_push`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_image_ptr(h: usize) -> *const u8 {
    let l = unsafe { &*(h as *const facetful_engine::load::TableLoad<Src>) };
    l.image().as_ptr()
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_image_len(h: usize) -> usize {
    let l = unsafe { &*(h as *const facetful_engine::load::TableLoad<Src>) };
    l.image().len()
}

/// Row groups whose bytes are complete; -1 until the header and
/// dictionaries are in.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_groups_ready(h: usize) -> i32 {
    let l = unsafe { &*(h as *const facetful_engine::load::TableLoad<Src>) };
    if l.header_ready() { l.groups_ready() as i32 } else { -1 }
}

/// Index these columns (names separated by NUL bytes) while the image
/// arrives. 0 ok, -1 a name is not a column (once the header is in).
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_index_columns(h: usize, ptr: *const u8, len: usize) -> i32 {
    let l = unsafe { &mut *(h as *mut facetful_engine::load::TableLoad<Src>) };
    let s = String::from_utf8_lossy(unsafe { core::slice::from_raw_parts(ptr, len) }).into_owned();
    let names: Vec<&str> = s.split('\0').collect();
    if l.index_columns(&names).is_ok() { 0 } else { -1 }
}

/// Index up to `groups` arrived row groups; returns the groups indexed so
/// far, -1 on a read error.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_index_step(h: usize, groups: u32) -> f64 {
    let l = unsafe { &mut *(h as *mut facetful_engine::load::TableLoad<Src>) };
    l.index_step(groups as usize).map(|n| n as f64).unwrap_or(-1.0)
}

/// The whole image is in: the table handle (0 if it is not a complete
/// image). Consumes the load. An index under way finishes through
/// `table_search_index_step`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_finish(h: usize) -> usize {
    let l = unsafe { Box::from_raw(h as *mut facetful_engine::load::TableLoad<Src>) };
    match l.finish() {
        Ok(t) => Box::into_raw(Box::new(t)) as usize,
        Err(_) => 0,
    }
}

/// Abandon a load.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn load_free(h: usize) {
    drop(unsafe { Box::from_raw(h as *mut facetful_engine::load::TableLoad<Src>) });
}

/// The table's word index as bytes (`Table::save_search_index`): a handle
/// read with `image_ptr` / `image_len` and freed with `image_free`, or 0
/// when there is no index.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_save(t: usize) -> usize {
    let t = unsafe { &*(t as *const T) };
    t.save_search_index().map_or(0, |b| Box::into_raw(Box::new(b)) as usize)
}

/// Use a saved word index over these columns (`Table::load_search_index`).
/// 0 in use, -1 refused (another build, table or columns, or damaged):
/// build it instead.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_load(t: usize, ptr: *const u8, len: usize, cols: *const u32, n: usize) -> i32 {
    let t = unsafe { &mut *(t as *mut T) };
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    let cols: Vec<usize> = unsafe { core::slice::from_raw_parts(cols, n) }.iter().map(|&c| c as usize).collect();
    if t.load_search_index(bytes, &cols).is_ok() { 0 } else { -1 }
}

/// Attach table `other`, the other part of `t`'s split image, to `t`
/// (`Table::attach`); `other` is consumed either way. 0 ok, -1 not the
/// other part (split id or row groups differ, or a column name repeats).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_attach(t: usize, other: usize) -> i32 {
    let t = unsafe { &mut *(t as *mut T) };
    let other = unsafe { Box::from_raw(other as *mut T) };
    if t.attach(*other).is_ok() { 0 } else { -1 }
}

/// Where the table's image is, for another reader of it: 1 and its address
/// and length in `out`, 2 and its OPFS file id, or 0 when it is in parts.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_image(t: usize, out: *mut u32) -> u32 {
    let t = unsafe { &*(t as *const T) };
    let (kind, a, b) = match t.image_source() {
        Some(Src::Mem(v)) => (1, v.as_ptr() as usize as u32, v.len() as u32),
        Some(Src::Opfs { file_id, .. }) => (2, *file_id, 0),
        None => (0, 0, 0),
    };
    unsafe {
        *out = a;
        *out.add(1) = b;
    }
    kind
}

/// Pre-touch a column's segments (background warming). Returns bytes read.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_warm(t: usize, col: u32) -> f64 {
    let t = unsafe { &mut *(t as *mut T) };
    t.warm_column(col as usize).map(|b| b as f64).unwrap_or(-1.0)
}

/// Filter-mask cache byte budget for this table; 0 disables the cache.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_set_mask_budget(t: usize, bytes: f64) {
    let t = unsafe { &mut *(t as *mut T) };
    t.masks().set_budget(bytes as usize);
}

/// (cached segments << 32) | cached KiB — cache observability for the JS side.
/// Byte budget for derived tables (materialized CTEs / subqueries) cached on
/// this table; 0 disables caching.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_set_derived_budget(t: usize, bytes: f64) {
    let t = unsafe { &mut *(t as *mut T) };
    t.set_derived_budget(bytes as usize);
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_cache_stats(t: usize) -> u64 {
    let t = unsafe { &*(t as *const T) };
    let (n, bytes) = t.cache_stats();
    ((n as u64) << 32) | (bytes as u64 / 1024)
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_total_rows(t: usize) -> u32 {
    let t = unsafe { &*(t as *const T) };
    t.catalog().total_rows as u32
}

/// Column index by name; -1 if absent.
#[cfg_attr(feature = "small", optimize(size))]
fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The table's catalog as JSON: `{version, rows, groups, target, sortedBy:
/// [{column, descending}], columns: [{name, kind, bytes, nulls, min?, max?,
/// dict?, clustered?}]}` — kind as the converter reports it, bytes the
/// column's on-disk total across groups, min/max folded over every group's
/// stats, dict the dictionary's entry count, clustered present (true) when
/// each value forms one run in file order. Returns the full length; when it exceeds `cap`
/// nothing is written and the caller retries with a bigger buffer.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_describe(t: usize, out: *mut u8, cap: usize) -> u32 {
    use facetful_engine::format::Stats;
    let t = unsafe { &mut *(t as *mut T) };
    let cat = t.catalog().clone(); // dictionary sizes below need `t` mutably
    let kinds = facetful_engine::format::compile::describe(&cat.schema);
    let mut s = String::new();
    s.push_str(&format!(
        "{{\"version\":{},\"rows\":{},\"groups\":{},\"target\":{},\"sortedBy\":[",
        cat.version, cat.total_rows, cat.groups.len(), cat.row_group_target
    ));
    for (i, k) in cat.sorted_by.iter().enumerate() {
        if i > 0 { s.push(','); }
        s.push_str("{\"column\":");
        json_str(&mut s, &cat.schema.columns[k.column as usize].name);
        s.push_str(&format!(",\"descending\":{}}}", k.descending));
    }
    s.push_str("],\"columns\":[");
    for (ci, c) in cat.schema.columns.iter().enumerate() {
        if ci > 0 { s.push(','); }
        let bytes: u64 = cat.groups.iter().map(|g| g.cols[ci].seg_lens.iter().map(|&l| l as u64).sum::<u64>()).sum();
        let nulls: u64 = cat.groups.iter().map(|g| g.cols[ci].null_count as u64).sum();
        let mut lo: Option<f64> = None;
        let mut hi: Option<f64> = None;
        let mut ints = false;
        for g in &cat.groups {
            let (a, b) = match g.cols[ci].stats {
                Stats::Int { min, max } => { ints = true; (min as f64, max as f64) }
                Stats::Float { min, max } => (min, max),
                Stats::None => continue,
            };
            lo = Some(lo.map_or(a, |x: f64| x.min(a)));
            hi = Some(hi.map_or(b, |x: f64| x.max(b)));
        }
        s.push_str("{\"name\":");
        json_str(&mut s, &c.name);
        s.push_str(",\"kind\":");
        json_str(&mut s, &kinds[ci]);
        s.push_str(&format!(",\"bytes\":{bytes},\"nulls\":{nulls}"));
        if let (Some(a), Some(b)) = (lo, hi) {
            if a.is_finite() && b.is_finite() {
                if ints { s.push_str(&format!(",\"min\":{},\"max\":{}", a as i64, b as i64)); }
                else { s.push_str(&format!(",\"min\":{a},\"max\":{b}")); }
            }
        }
        if c.is_dict() {
            let n = t.dictionary(ci).map(|d| d.len()).unwrap_or(0);
            s.push_str(&format!(",\"dict\":{n}"));
            // the dictionary's own bytes, which "bytes" (the codes) leaves out
            if let Some(d) = cat.dicts.get(ci).copied().flatten() {
                s.push_str(&format!(",\"dictBytes\":{}", d.offsets_len as u64 + d.bytes_len as u64));
            }
        }
        if cat.clustered.get(ci).copied().unwrap_or(false) {
            s.push_str(",\"clustered\":true");
        }
        s.push('}');
    }
    s.push_str("]}");
    if s.len() <= cap {
        unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), out, s.len()) };
    }
    s.len() as u32
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_col_by_name(t: usize, name_ptr: *const u8, name_len: usize) -> i32 {
    let t = unsafe { &*(t as *const T) };
    let name = unsafe { core::slice::from_raw_parts(name_ptr, name_len) };
    match core::str::from_utf8(name).ok().and_then(|n| t.column_index(n)) {
        Some(i) => i as i32,
        None => -1,
    }
}

/// Start building the search() word index over `n` text columns (indices at
/// `cols`) a row group at a time; `table_search_index_step` does the work.
/// 0, or -1 when the dictionaries cannot be read.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_begin(t: usize, cols: *const u32, n: usize) -> i32 {
    let t = unsafe { &mut *(t as *mut T) };
    let cols: Vec<usize> = unsafe { core::slice::from_raw_parts(cols, n) }.iter().map(|&c| c as usize).collect();
    match t.begin_search_index(&cols) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// Whether an index over `cols` could be built (every column text, the row
/// groups within the index's limit), without touching the index there is.
/// 0 yes, -1 no.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_check(t: usize, cols: *const u32, n: usize) -> i32 {
    let t = unsafe { &*(t as *const T) };
    let cols: Vec<usize> = unsafe { core::slice::from_raw_parts(cols, n) }.iter().map(|&c| c as usize).collect();
    match facetful_engine::search_index::check_table(t.catalog(), &cols) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// Index up to `groups` more row groups of the build in progress. Returns
/// the row groups left (0: finished, the index is in use), or -1 when a
/// segment cannot be read (the build is dropped; search() keeps scanning).
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_step(t: usize, groups: u32) -> f64 {
    let t = unsafe { &mut *(t as *mut T) };
    match t.search_index_step(groups as usize) {
        Ok(left) => left as f64,
        Err(_) => -1.0,
    }
}

/// (word, row) pairs the finished index holds, 0 without one.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_pairs(t: usize) -> f64 {
    let t = unsafe { &*(t as *const T) };
    t.search_index().map_or(0.0, |i| i.stats().pairs as f64)
}

#[cfg(feature = "search")]
static mut SUGGEST_JSON: String = String::new();

/// search()'s suggestions for query `q` over `n` text columns, within the
/// rows the WHERE condition `filter` keeps (empty: all rows), as JSON:
/// `{indexed, prefixRows, completions: [{word, query}], corrected: [{word,
/// to: [...]}], didYouMean: query | null}`, or `{error}`. Returns its byte
/// length; `search_suggest_read` copies it out.
#[cfg(feature = "search")]
#[no_mangle]
#[allow(clippy::too_many_arguments)]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_suggest(
    t: usize,
    cols: *const u32,
    n: usize,
    q_ptr: *const u8,
    q_len: usize,
    f_ptr: *const u8,
    f_len: usize,
    limit: u32,
    did_you_mean: u32,
) -> u32 {
    use facetful_engine::sql::exec::SuggestOptions;
    let t = unsafe { &mut *(t as *mut T) };
    let cols: Vec<usize> = unsafe { core::slice::from_raw_parts(cols, n) }.iter().map(|&c| c as usize).collect();
    let q = core::str::from_utf8(unsafe { core::slice::from_raw_parts(q_ptr, q_len) }).unwrap_or("");
    let f = core::str::from_utf8(unsafe { core::slice::from_raw_parts(f_ptr, f_len) }).unwrap_or("");
    let opts = SuggestOptions { limit: limit as usize, did_you_mean: did_you_mean != 0 };
    let mut out = String::new();
    match facetful_engine::sql::search_suggest(t, &cols, q, Some(f), &opts) {
        Ok(s) => {
            out.push_str(&format!("{{\"indexed\":{},\"prefixRows\":{},\"completions\":[", s.indexed, s.prefix_rows));
            for (i, c) in s.completions.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str("{\"word\":");
                json_str(&mut out, &c.word);
                out.push_str(",\"query\":");
                json_str(&mut out, &c.query);
                out.push('}');
            }
            out.push_str("],\"corrected\":[");
            for (i, (w, to)) in s.corrected.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str("{\"word\":");
                json_str(&mut out, w);
                out.push_str(",\"to\":[");
                for (j, x) in to.iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    json_str(&mut out, x);
                }
                out.push_str("]}");
            }
            out.push_str("],\"didYouMean\":");
            match &s.did_you_mean {
                Some(q) => json_str(&mut out, q),
                None => out.push_str("null"),
            }
            out.push('}');
        }
        Err(d) => {
            out.push_str("{\"error\":");
            json_str(&mut out, &d.render(f));
            out.push('}');
        }
    }
    let len = out.len() as u32;
    unsafe { *core::ptr::addr_of_mut!(SUGGEST_JSON) = out };
    len
}

/// Copy the last `table_search_suggest` JSON into `out` (up to `cap` bytes).
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn search_suggest_read(out: *mut u8, cap: usize) -> u32 {
    let s = unsafe { &*core::ptr::addr_of!(SUGGEST_JSON) };
    let n = s.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), out, n) };
    n as u32
}

/// The index build's wasm memory size (MB) at four points.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_mem(t: usize, i: u32) -> u32 {
    let t = unsafe { &*(t as *const T) };
    t.search_index().map_or(0, |x| x.stats().mem_mb[i as usize & 3])
}

/// Bytes the table's word index holds (row lists + vocabulary), 0 without one.
#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_search_index_bytes(t: usize) -> f64 {
    let t = unsafe { &*(t as *const T) };
    t.search_index().map_or(0.0, |i| {
        let s = i.stats();
        (s.list_bytes + s.vocab_bytes) as f64
    })
}

#[cfg(feature = "search")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_drop_search_index(t: usize) {
    let t = unsafe { &mut *(t as *mut T) };
    t.drop_search_index();
}

// ---------------- M4: SQL across the boundary ----------------
//
// Results cross as column-major buffers (the round-2 decision): numbers as
// f64 (analytics-safe to 2^53), text as offsets + one UTF-8 blob, nulls as a
// validity bitmap. JS views the buffers in wasm memory, copies what it keeps
// (transferables), then frees the handle. Strings NEVER cross as JS arrays.

use facetful_engine::sql::exec::{QueryResult, Val};
use facetful_engine::sql::{run_query_with, Catalog};

/// The worker's registry of loaded tables, mirrored here so a query can name
/// them in FROM / JOIN: (name, handle, identity). Identity increments per
/// registration, so a table reloaded under the same name is a different key.
static mut CATALOG: Vec<(String, usize, u64)> = Vec::new();
static mut NEXT_ID: u64 = 1;
/// With strict table names (`set_strict_tables`), a FROM or JOIN name that
/// is no CTE and no registered table is an error, rather than another
/// spelling of the queried table (when that table is registered).
static mut STRICT_TABLES: bool = false;

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn set_strict_tables(on: u32) {
    unsafe { STRICT_TABLES = on != 0 }
}

/// Register (or re-register) `handle` under `name`. Handle 0: the table of
/// that name was dropped, and the name is an error until it is a table's again.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn catalog_register(name_ptr: *const u8, name_len: usize, handle: usize) {
    let name = unsafe { core::slice::from_raw_parts(name_ptr, name_len) };
    let Ok(name) = core::str::from_utf8(name) else { return };
    unsafe {
        let cat = &mut *core::ptr::addr_of_mut!(CATALOG);
        cat.retain(|(n, h, _)| n != name && (*h != 0 || !n.eq_ignore_ascii_case(name)));
        let id = NEXT_ID;
        NEXT_ID += 1;
        cat.push((name.to_string(), handle, id));
    }
}

/// Free a table, and forget every name bound to it. (A prepared result over
/// it finds its registration gone and does not touch it.)
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_free(handle: usize) {
    unsafe {
        let cat = &mut *core::ptr::addr_of_mut!(CATALOG);
        cat.retain(|(_, h, _)| *h != handle);
        drop(Box::from_raw(handle as *mut T));
    }
}

/// The registry as the running query sees it: every table but its own.
struct WasmCatalog {
    base: usize,
}

impl WasmCatalog {
    /// The entry `name` names: its exact spelling, else the one name equal
    /// to it ignoring ASCII case (SQLite's table names ignore case).
    #[cfg_attr(feature = "small", optimize(size))]
    fn find(name: &str) -> Option<&'static (String, usize, u64)> {
        let cat = unsafe { &*core::ptr::addr_of!(CATALOG) };
        cat.iter().find(|(n, _, _)| n == name).or_else(|| {
            let mut m = cat.iter().filter(|(n, _, _)| n.eq_ignore_ascii_case(name));
            let first = m.next()?;
            m.next().is_none().then_some(first)
        })
    }
}

impl Catalog<Src> for WasmCatalog {
    #[cfg_attr(feature = "small", optimize(size))]
    fn table(&mut self, name: &str) -> Option<(&mut T, u64)> {
        let (_, h, id) = Self::find(name).filter(|(_, h, _)| *h != self.base && *h != 0)?;
        Some((unsafe { &mut *(*h as *mut T) }, *id))
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn is_self(&self, name: &str) -> bool {
        Self::find(name).is_some_and(|(_, h, _)| *h == self.base)
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn is_none(&self, name: &str) -> bool {
        let cat = unsafe { &*core::ptr::addr_of!(CATALOG) };
        let strict = unsafe { STRICT_TABLES };
        (strict && cat.iter().any(|(_, h, _)| *h == self.base)) || Self::find(name).is_some_and(|(_, h, _)| *h == 0)
    }
}

pub struct ColBuf {
    kind: u32, // 1 = int (as f64), 2 = float, 3 = bool (u8), 4 = text
    name: String,
    f64s: Vec<f64>,
    bools: Vec<u8>,
    offsets: Vec<u32>,
    bytes: Vec<u8>,
    validity: Vec<u8>, // bit i set = present
    /// text from a dictionary column, when the query asked to keep
    /// dictionaries: one code per row into a dictionary compacted to the
    /// entries the rows use (`dict_offsets` has len+1 entries) and
    /// `offsets`/`bytes` empty. Otherwise the column is expanded to the
    /// per-row form inside `query_run_opts` — never inside a `col_*` getter:
    /// a getter that allocates can grow the memory after JS has taken its
    /// view of it, and a grown memory detaches that view.
    codes: Vec<u16>,
    /// codes wider than u16: a plain text column encoded here with more than
    /// 65,535 distinct values (`col_codes_width` says which vector is live)
    codes32: Vec<u32>,
    dict_offsets: Vec<u32>,
    dict_bytes: Vec<u8>,
}

impl ColBuf {
    #[cfg_attr(feature = "small", optimize(size))]
    fn dict_len(&self) -> usize {
        self.dict_offsets.len().saturating_sub(1)
    }
}

/// 64-bit word-at-a-time multiply-xor hash of a byte string. The map below is
/// keyed by this value through an identity hasher: probing compares 8-byte
/// keys, not byte slices, and every string is hashed exactly once.
#[cfg_attr(feature = "small", optimize(size))]
fn str_hash(bytes: &[u8]) -> u64 {
    let mut h = 0x243F_6A88_85A3_08D3u64 ^ (bytes.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        h = (h ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(0x100_0000_01B3).rotate_left(31);
    }
    let rest = chunks.remainder();
    if !rest.is_empty() {
        let mut buf = [0u8; 8];
        buf[..rest.len()].copy_from_slice(rest);
        h = (h ^ u64::from_le_bytes(buf)).wrapping_mul(0x100_0000_01B3).rotate_left(31);
    }
    h ^= h >> 32;
    h.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (h >> 29)
}

#[derive(Default)]
struct Identity(u64);
impl core::hash::Hasher for Identity {
    #[cfg_attr(feature = "small", optimize(size))]
    fn finish(&self) -> u64 {
        self.0
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn write(&mut self, _: &[u8]) {
        unreachable!("keys are u64")
    }
    #[cfg_attr(feature = "small", optimize(size))]
    fn write_u64(&mut self, k: u64) {
        self.0 = k;
    }
}

/// Dictionary-encode a per-row text column when that pays (the compiler's
/// rule: fewer distinct values than half the rows): `(codes, dict offsets,
/// dict bytes)` in first-appearance order, NULL rows as code 0. Gives up
/// early: when a probe of 4,096 rows spread evenly over the column finds
/// nine in ten distinct (an identifier column costs the probe, not half a
/// pass — spread, because a result sorted by date can look unique at its
/// head and repeat everywhere else), and the moment the distinct count
/// proves the rule cannot hold. A 64-bit hash collision between two
/// different strings gives up too, so the encoding is exact.
#[cfg_attr(feature = "small", optimize(size))]
fn encode_text(offsets: &[u32], bytes: &[u8], valid: &[u8], rows: usize) -> Option<(Vec<u32>, Vec<u32>, Vec<u8>)> {
    use std::collections::HashMap;
    const PROBE: usize = 4096;
    if rows > PROBE * 2 {
        let mut set: HashMap<u64, (), core::hash::BuildHasherDefault<Identity>> =
            HashMap::with_capacity_and_hasher(PROBE + 16, Default::default());
        let mut probed = 0usize;
        for k in 0..PROBE {
            let i = k * (rows / PROBE);
            if valid[i / 8] >> (i % 8) & 1 != 0 {
                set.insert(str_hash(&bytes[offsets[i] as usize..offsets[i + 1] as usize]), ());
                probed += 1;
            }
        }
        if probed > 0 && set.len() * 10 > probed * 9 {
            return None;
        }
    }
    let mut index: HashMap<u64, u32, core::hash::BuildHasherDefault<Identity>> =
        HashMap::with_capacity_and_hasher((rows / 4).min(1 << 20) + 16, Default::default());
    let mut codes = Vec::with_capacity(rows);
    let mut doffs = vec![0u32];
    let mut dbytes = Vec::new();
    for i in 0..rows {
        if valid[i / 8] >> (i % 8) & 1 == 0 {
            codes.push(0);
            continue;
        }
        let s = &bytes[offsets[i] as usize..offsets[i + 1] as usize];
        let next = index.len() as u32;
        let code = *index.entry(str_hash(s)).or_insert(next);
        if code == next {
            if index.len() * 2 > rows {
                return None; // more than half distinct already: cannot pay
            }
            dbytes.extend_from_slice(s);
            doffs.push(dbytes.len() as u32);
        } else {
            let (a, b) = (doffs[code as usize] as usize, doffs[code as usize + 1] as usize);
            if &dbytes[a..b] != s {
                return None; // hash collision: leave the column as text
            }
        }
        codes.push(code);
    }
    Some((codes, doffs, dbytes))
}

pub enum Outcome {
    Ok { cols: Vec<ColBuf>, rows: usize, scanned: u32, total: u32 },
    Err(String),
    /// a materialized query: a compiled image, taken with `outcome_image`
    #[cfg(feature = "write")]
    Image(Vec<u8>),
}

#[cfg_attr(feature = "small", optimize(size))]
fn columnize(mut r: QueryResult, keep_dict: bool, encode: bool) -> Outcome {
    // columnar channel: typed vectors move straight into ColBufs (near-memcpy)
    if let Some(out_cols) = r.cols.take() {
        use facetful_engine::sql::binder::Ty;
        use facetful_engine::sql::exec::OutCol;
        let rows = r.out_rows;
        let mut cols = Vec::with_capacity(out_cols.len());
        for ((oc, name), ty) in out_cols.into_iter().zip(&r.columns).zip(&r.col_types) {
            let kind_of = |fallback: u32| match ty {
                Ty::Date => 5,
                Ty::Timestamp => 6,
                _ => fallback,
            };
            let mut c = ColBuf {
                kind: 0,
                name: name.clone(),
                f64s: Vec::new(),
                bools: Vec::new(),
                offsets: Vec::new(),
                bytes: Vec::new(),
                validity: Vec::new(),
                codes: Vec::new(),
                codes32: Vec::new(),
                dict_offsets: Vec::new(),
                dict_bytes: Vec::new(),
            };
            match oc {
                OutCol::F64 { v, valid } => {
                    c.kind = kind_of(2);
                    c.f64s = v;
                    c.validity = valid;
                }
                OutCol::I64 { v, valid } => {
                    c.kind = kind_of(1);
                    c.f64s = v.into_iter().map(|x| x as f64).collect();
                    c.validity = valid;
                }
                OutCol::Bool { v, valid } => {
                    c.kind = 3;
                    c.bools = v;
                    c.validity = valid;
                }
                OutCol::Text { offsets, bytes, valid } => {
                    c.kind = 4;
                    // flag bit 1: a plain text column is encoded here when
                    // fewer than half its rows are distinct (d58)
                    match if encode && rows >= 16 { encode_text(&offsets, &bytes, &valid, rows) } else { None } {
                        Some((codes, doffs, dbytes)) => {
                            if doffs.len() - 1 <= u16::MAX as usize {
                                c.codes = codes.iter().map(|&x| x as u16).collect();
                            } else {
                                c.codes32 = codes;
                            }
                            c.dict_offsets = doffs;
                            c.dict_bytes = dbytes;
                        }
                        None => {
                            c.offsets = offsets;
                            c.bytes = bytes;
                        }
                    }
                    c.validity = valid;
                }
                OutCol::Dict { codes, dict, valid } if keep_dict => {
                    c.kind = 4;
                    let (codes, used) = facetful_engine::sql::exec::compact_dict(&codes, &dict, &valid, rows);
                    c.codes = codes;
                    c.dict_offsets.push(0);
                    for s in &used {
                        c.dict_bytes.extend_from_slice(s.as_bytes());
                        c.dict_offsets.push(c.dict_bytes.len() as u32);
                    }
                    c.validity = valid;
                }
                OutCol::Dict { codes, dict, valid } => {
                    // the per-row form, straight from the full dictionary
                    c.kind = 4;
                    c.offsets.reserve(rows + 1);
                    c.offsets.push(0);
                    for (i, &code) in codes.iter().enumerate() {
                        if valid[i / 8] >> (i % 8) & 1 != 0 {
                            if let Some(s) = dict.get(code as usize) {
                                c.bytes.extend_from_slice(s.as_bytes());
                            }
                        }
                        c.offsets.push(c.bytes.len() as u32);
                    }
                    c.validity = valid;
                }
            }
            cols.push(c);
        }
        return Outcome::Ok { cols, rows, scanned: 0, total: 0 };
    }
    let rows = r.rows.len();
    let mut cols = Vec::with_capacity(r.columns.len());
    for (ci, name) in r.columns.iter().enumerate() {
        // kind from the bound type; date/timestamp cross as f64 days/ms with
        // their own kinds so the JS side can materialize ISO strings
        use facetful_engine::sql::binder::Ty;
        let mut kind = match r.col_types[ci] {
            Ty::Int => 1,
            Ty::Float => 2,
            Ty::Bool => 3,
            Ty::Text => 4,
            Ty::Date => 5,
            Ty::Timestamp => 6,
            // NULL literal column: type from the first non-null value
            Ty::Null => 0,
        };
        for row in &r.rows {
            if kind != 0 {
                break;
            }
            kind = match &row[ci] {
                Val::Null => continue,
                Val::Int(_) => 1,
                Val::Float(_) => 2,
                Val::Bool(_) => 3,
                Val::Text(_) => 4,
            };
        }
        if kind == 0 {
            kind = 2;
        }
        let mut c = ColBuf {
            kind,
            name: name.clone(),
            f64s: Vec::new(),
            bools: Vec::new(),
            offsets: Vec::new(),
            bytes: Vec::new(),
            validity: vec![0u8; (rows + 7) / 8],
            codes: Vec::new(),
            codes32: Vec::new(),
            dict_offsets: Vec::new(),
            dict_bytes: Vec::new(),
        };
        if kind == 4 {
            c.offsets.push(0);
        }
        for (ri, row) in r.rows.iter().enumerate() {
            let v = &row[ci];
            if !matches!(v, Val::Null) {
                c.validity[ri / 8] |= 1 << (ri % 8);
            }
            match kind {
                1 | 2 | 5 | 6 => c.f64s.push(match v {
                    Val::Int(i) => *i as f64,
                    Val::Float(f) => *f,
                    _ => 0.0,
                }),
                3 => c.bools.push(matches!(v, Val::Bool(true)) as u8),
                _ => {
                    if let Val::Text(s) = v {
                        c.bytes.extend_from_slice(s.as_bytes());
                    }
                    c.offsets.push(c.bytes.len() as u32);
                }
            }
        }
        cols.push(c);
    }
    Outcome::Ok { cols, rows, scanned: 0, total: 0 }
}

/// The last `sql_bind` result: the statement, or the rendered error.
static mut BOUND: String = String::new();

/// Conservative preflight for the worker experiment. Parameters can only
/// become literals. Leave diagnostics to the real query, including in batches.
#[cfg(feature = "runtime-modules")]
#[no_mangle]
pub extern "C" fn sql_needs_search(ptr: *const u8, len: usize) -> bool {
    use facetful_engine::sql::lexer::{lex, Tok};
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    let Ok(src) = core::str::from_utf8(bytes) else { return false };
    let Ok(tokens) = lex(src) else { return false };
    tokens.windows(2).any(|pair| {
        matches!(&pair[0].tok, Tok::Ident(s) | Tok::QuotedIdent(s)
            if s.eq_ignore_ascii_case("search") || s.eq_ignore_ascii_case("search_rank"))
            && matches!(pair[1].tok, Tok::LParen)
    })
}

/// Replace the parameters of the statement at `sql_ptr` with literals:
/// `vals_ptr..vals_len` holds name, NUL, SQL literal, NUL, … Returns the
/// result's byte length, with the top bit set when it is an error message;
/// `sql_bind_copy` copies it out.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn sql_bind(sql_ptr: *const u8, sql_len: usize, vals_ptr: *const u8, vals_len: usize) -> u32 {
    let sql = unsafe { core::slice::from_raw_parts(sql_ptr, sql_len) };
    let vals = unsafe { core::slice::from_raw_parts(vals_ptr, vals_len) };
    let (out, err) = match (core::str::from_utf8(sql), core::str::from_utf8(vals)) {
        (Ok(sql), Ok(vals)) => {
            let parts: Vec<&str> = if vals.is_empty() { Vec::new() } else { vals.split('\0').collect() };
            let pairs: Vec<(&str, &str)> = parts.chunks(2).map(|c| (c[0], c.get(1).copied().unwrap_or(""))).collect();
            match facetful_engine::sql::bind_params(sql, &pairs) {
                Ok(s) => (s, false),
                Err(d) => (d.render(sql), true),
            }
        }
        _ => ("query is not valid UTF-8".to_string(), true),
    };
    let n = out.len() as u32 | if err { 1 << 31 } else { 0 };
    unsafe { *core::ptr::addr_of_mut!(BOUND) = out };
    n
}

/// Copy the last `sql_bind` result into `out` (its length bytes).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn sql_bind_copy(out: *mut u8) {
    let s = unsafe { core::mem::take(&mut *core::ptr::addr_of_mut!(BOUND)) };
    unsafe { core::slice::from_raw_parts_mut(out, s.len()) }.copy_from_slice(s.as_bytes());
}

/// Run SQL against a table handle. Always returns an Outcome handle;
/// check `outcome_is_err` before reading columns. Dictionary text columns
/// come expanded to per-row offsets/bytes.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn query_run(t: usize, sql_ptr: *const u8, sql_len: usize) -> usize {
    query_run_opts(t, sql_ptr, sql_len, 0)
}

/// `query_run` with flags: bit 0 keeps dictionary text columns as codes +
/// a compacted dictionary (`col_dict_len` > 0) instead of expanding them;
/// bit 1 also dictionary-encodes plain text columns when that pays (a hash
/// pass over their values). Every allocation the result needs happens here,
/// so the `col_*` getters never grow the memory under a JS view of it.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn query_run_opts(t: usize, sql_ptr: *const u8, sql_len: usize, flags: u32) -> usize {
    facetful_engine::set_clock(clock);
    let keep_dict = flags & 1 != 0;
    let encode_text = flags & 2 != 0;
    let t_handle = t;
    let t = unsafe { &mut *(t as *mut T) };
    let sql = unsafe { core::slice::from_raw_parts(sql_ptr, sql_len) };
    let outcome = match core::str::from_utf8(sql) {
        Err(_) => Outcome::Err("query is not valid UTF-8".into()),
        Ok(sql) => match run_query_with(t, sql, &mut WasmCatalog { base: t_handle }) {
            Ok(r) => {
                let (sg, tg) = (r.scanned_groups as u32, r.total_groups as u32);
                match columnize(r, keep_dict, encode_text) {
                    Outcome::Ok { cols, rows, .. } => {
                        Outcome::Ok { cols, rows, scanned: sg, total: tg }
                    }
                    e => e,
                }
            }
            Err(d) => Outcome::Err(d.render(sql)),
        },
    };
    Box::into_raw(Box::new(outcome)) as usize
}

/// Experimental fast entry. Zero asks the worker to install General and
/// submit the original batch there. Bit 2 requests single-query ordering.
/// No UDF is invoked on this path.
#[cfg(feature = "facet-base")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn query_facets(t: usize, sql_ptr: *const u8, sql_len: usize, flags: u32) -> usize {
    facetful_engine::set_clock(clock);
    let bytes = unsafe { core::slice::from_raw_parts(sql_ptr, sql_len) };
    let Ok(all) = core::str::from_utf8(bytes) else { return 0 };
    let single = flags & 4 != 0;
    let srcs: Vec<_> = if single { vec![all] } else { all.split('\0').collect() };
    let table = unsafe { &mut *(t as *mut T) };
    let Some(results) = facetful_engine::sql::try_facets(table, &srcs, &mut WasmCatalog { base: t }, single) else {
        return 0;
    };
    let outcomes: Vec<usize> = results.into_iter().map(|r| {
        let (sg, tg) = (r.scanned_groups as u32, r.total_groups as u32);
        let mut o = columnize(r, flags & 1 != 0, flags & 2 != 0);
        if let Outcome::Ok { scanned, total, .. } = &mut o {
            *scanned = sg;
            *total = tg;
        }
        Box::into_raw(Box::new(o)) as usize
    }).collect();
    Box::into_raw(Box::new(outcomes)) as usize
}

/// Several statements in one call (design.sv d59): `sql_ptr..sql_len` holds
/// them separated by NUL. Statements the fused kernel can run share masks
/// and lanes; the rest run one by one. Returns a batch handle: `batch_len`
/// outcomes, each taken with `batch_outcome` (an ordinary outcome handle the
/// caller frees with `outcome_free`), then `batch_free`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn query_batch(t: usize, sql_ptr: *const u8, sql_len: usize, flags: u32) -> usize {
    facetful_engine::set_clock(clock);
    let keep_dict = flags & 1 != 0;
    let encode_text = flags & 2 != 0;
    let t_handle = t;
    let t = unsafe { &mut *(t as *mut T) };
    let bytes = unsafe { core::slice::from_raw_parts(sql_ptr, sql_len) };
    let outcomes: Vec<usize> = match core::str::from_utf8(bytes) {
        Err(_) => vec![Box::into_raw(Box::new(Outcome::Err("query is not valid UTF-8".into()))) as usize],
        Ok(all) => {
            let srcs: Vec<&str> = all.split('\0').collect();
            facetful_engine::sql::run_batch_with(t, &srcs, &mut WasmCatalog { base: t_handle })
                .into_iter()
                .zip(&srcs)
                .map(|(r, src)| {
                    let o = match r {
                        Ok(r) => {
                            let (sg, tg) = (r.scanned_groups as u32, r.total_groups as u32);
                            match columnize(r, keep_dict, encode_text) {
                                Outcome::Ok { cols, rows, .. } => Outcome::Ok { cols, rows, scanned: sg, total: tg },
                                e => e,
                            }
                        }
                        Err(d) => Outcome::Err(d.render(src)),
                    };
                    Box::into_raw(Box::new(o)) as usize
                })
                .collect()
        }
    };
    Box::into_raw(Box::new(outcomes)) as usize
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn batch_len(h: usize) -> u32 {
    unsafe { &*(h as *const Vec<usize>) }.len() as u32
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn batch_outcome(h: usize, i: usize) -> usize {
    unsafe { &*(h as *const Vec<usize>) }.get(i).copied().unwrap_or(0)
}

/// Frees the list only; each outcome is freed by its reader.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn batch_free(h: usize) {
    drop(unsafe { Box::from_raw(h as *mut Vec<usize>) });
}

#[cfg_attr(feature = "small", optimize(size))]
fn outcome(h: usize) -> &'static Outcome {
    unsafe { &*(h as *const Outcome) }
}

/// Materialize `sql` over table `t` into a compiled image. The outcome is
/// `Image` on success (take it with `outcome_image`, then `image_open_table`
/// or `image_ptr`/`image_len`) or `Err` with the rendered diagnostic.
#[cfg(feature = "write")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn table_materialize(
    t: usize,
    sql_ptr: *const u8,
    sql_len: usize,
    group_target: u32,
) -> usize {
    facetful_engine::set_clock(clock);
    let t_handle = t;
    let t = unsafe { &mut *(t as *mut T) };
    let sql = unsafe { core::slice::from_raw_parts(sql_ptr, sql_len) };
    let outcome = match core::str::from_utf8(sql) {
        Err(_) => Outcome::Err("query is not valid UTF-8".into()),
        Ok(sql) => match facetful_engine::materialize::materialize_with(
            t,
            sql,
            group_target,
            &mut WasmCatalog { base: t_handle },
        ) {
            Ok(image) => Outcome::Image(image),
            Err(d) => Outcome::Err(d.render(sql)),
        },
    };
    Box::into_raw(Box::new(outcome)) as usize
}

/// Move a materialized image out of its outcome as an image handle
/// (0 when the outcome is not an image).
#[cfg(feature = "write")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn outcome_image(h: usize) -> usize {
    let o = unsafe { &mut *(h as *mut Outcome) };
    match o {
        Outcome::Image(img) => Box::into_raw(Box::new(core::mem::take(img))) as usize,
        _ => 0,
    }
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn outcome_is_err(h: usize) -> u32 {
    matches!(outcome(h), Outcome::Err(_)) as u32
}

/// Copy the rendered error into out (cap bytes); returns byte length.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn outcome_error(h: usize, out: *mut u8, cap: usize) -> u32 {
    let Outcome::Err(e) = outcome(h) else { return 0 };
    copy_error(e, out, cap)
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn outcome_rows(h: usize) -> u32 {
    match outcome(h) {
        Outcome::Ok { rows, .. } => *rows as u32,
        _ => 0,
    }
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn outcome_cols(h: usize) -> u32 {
    match outcome(h) {
        Outcome::Ok { cols, .. } => cols.len() as u32,
        _ => 0,
    }
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn outcome_scan_stats(h: usize) -> u64 {
    match outcome(h) {
        Outcome::Ok { scanned, total, .. } => ((*total as u64) << 32) | *scanned as u64,
        _ => 0,
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn col(h: usize, i: usize) -> Option<&'static ColBuf> {
    match outcome(h) {
        Outcome::Ok { cols, .. } => cols.get(i),
        _ => None,
    }
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_kind(h: usize, i: usize) -> u32 {
    col(h, i).map_or(0, |c| c.kind)
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_name(h: usize, i: usize, out: *mut u8, cap: usize) -> u32 {
    let Some(c) = col(h, i) else { return 0 };
    let b = c.name.as_bytes();
    let n = b.len().min(cap);
    unsafe { core::slice::from_raw_parts_mut(out, n) }.copy_from_slice(&b[..n]);
    n as u32
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_f64_ptr(h: usize, i: usize) -> *const f64 {
    col(h, i).map_or(core::ptr::null(), |c| c.f64s.as_ptr())
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_bools_ptr(h: usize, i: usize) -> *const u8 {
    col(h, i).map_or(core::ptr::null(), |c| c.bools.as_ptr())
}

// Text columns come in two forms: per-row offsets/bytes, or — when the query
// ran with the keep-dictionaries flag and the column is dictionary-backed —
// codes + a compacted dictionary (`col_dict_len` > 0, offsets/bytes empty).
// None of these getters allocates.

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_offsets_ptr(h: usize, i: usize) -> *const u32 {
    col(h, i).map_or(core::ptr::null(), |c| c.offsets.as_ptr())
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_bytes_ptr(h: usize, i: usize) -> *const u8 {
    col(h, i).map_or(core::ptr::null(), |c| c.bytes.as_ptr())
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_bytes_len(h: usize, i: usize) -> u32 {
    col(h, i).map_or(0, |c| c.bytes.len() as u32)
}

/// Dictionary entries behind a text column (0 = plain text, per-row form only).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_dict_len(h: usize, i: usize) -> u32 {
    col(h, i).map_or(0, |c| c.dict_len() as u32)
}

/// Bytes per code: 2 or 4 (0 when the column has no codes).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_codes_width(h: usize, i: usize) -> u32 {
    col(h, i).map_or(0, |c| if !c.codes32.is_empty() { 4 } else if !c.codes.is_empty() { 2 } else { 0 })
}

/// One code per row, `col_codes_width` bytes each (valid when `col_dict_len` > 0).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_codes_ptr(h: usize, i: usize) -> *const u8 {
    col(h, i).map_or(core::ptr::null(), |c| {
        if !c.codes32.is_empty() { c.codes32.as_ptr() as *const u8 } else { c.codes.as_ptr() as *const u8 }
    })
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_dict_offsets_ptr(h: usize, i: usize) -> *const u32 {
    col(h, i).map_or(core::ptr::null(), |c| c.dict_offsets.as_ptr())
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_dict_bytes_ptr(h: usize, i: usize) -> *const u8 {
    col(h, i).map_or(core::ptr::null(), |c| c.dict_bytes.as_ptr())
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_dict_bytes_len(h: usize, i: usize) -> u32 {
    col(h, i).map_or(0, |c| c.dict_bytes.len() as u32)
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn col_validity_ptr(h: usize, i: usize) -> *const u8 {
    col(h, i).map_or(core::ptr::null(), |c| c.validity.as_ptr())
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn outcome_free(h: usize) {
    drop(unsafe { Box::from_raw(h as *mut Outcome) });
}

// ---------------- retained results (docs/result-handles.sv) ----------------
//
// `prepared_run` runs a statement and keeps its result in here: the rows of
// a plain SELECT as row ids, anything else whole. `prepared_page` gives a
// block of it as an ordinary outcome (read with the `col_*` getters), and
// `prepared_sort` re-orders it. JS frees it with `prepared_free`.

pub struct PreparedH {
    p: facetful_engine::sql::Prepared,
    table: usize,
    /// the table's catalog registrations when prepared (empty: not registered)
    ids: Vec<u64>,
}

type PreparedOutcome = Result<PreparedH, String>;

#[cfg_attr(feature = "small", optimize(size))]
fn prepared(h: usize) -> &'static mut PreparedOutcome {
    unsafe { &mut *(h as *mut PreparedOutcome) }
}

/// The table behind a handle, unless it has been replaced: every name it was
/// loaded under now means another table, so its rows are no longer what a
/// query over that name gives.
#[cfg_attr(feature = "small", optimize(size))]
fn prepared_table(h: &PreparedH) -> Result<&'static mut T, String> {
    let cat = unsafe { &*core::ptr::addr_of!(CATALOG) };
    if !h.ids.is_empty() && !cat.iter().any(|(_, t, id)| *t == h.table && h.ids.contains(id)) {
        return Err("result handle is stale: its table was replaced; prepare the statement again".into());
    }
    Ok(unsafe { &mut *(h.table as *mut T) })
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_run(t: usize, sql_ptr: *const u8, sql_len: usize) -> usize {
    facetful_engine::set_clock(clock);
    let table = unsafe { &mut *(t as *mut T) };
    let sql = unsafe { core::slice::from_raw_parts(sql_ptr, sql_len) };
    let out: PreparedOutcome = match core::str::from_utf8(sql) {
        Err(_) => Err("query is not valid UTF-8".into()),
        Ok(sql) => match facetful_engine::sql::prepare_with(table, sql, &mut WasmCatalog { base: t }) {
            Ok(p) => {
                let cat = unsafe { &*core::ptr::addr_of!(CATALOG) };
                let ids = cat.iter().filter(|(_, h, _)| *h == t).map(|(_, _, id)| *id).collect();
                Ok(PreparedH { p, table: t, ids })
            }
            Err(d) => Err(d.render(sql)),
        },
    };
    Box::into_raw(Box::new(out)) as usize
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_is_err(h: usize) -> u32 {
    prepared(h).is_err() as u32
}

/// Copy the rendered error into out (cap bytes); returns byte length.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_error(h: usize, out: *mut u8, cap: usize) -> u32 {
    let Err(e) = prepared(h) else { return 0 };
    copy_error(e, out, cap)
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_rows(h: usize) -> u32 {
    prepared(h).as_ref().map_or(0, |h| h.p.rows() as u32)
}

/// 2: rows of the table with row ids held; 1: rows of the table in table
/// order (no ids); 0: a computed result kept whole.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_kind(h: usize) -> u32 {
    prepared(h).as_ref().map_or(0, |h| h.p.is_rows() as u32 + h.p.has_row_ids() as u32)
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_cols(h: usize) -> u32 {
    prepared(h).as_ref().map_or(0, |h| h.p.columns().len() as u32)
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_col_name(h: usize, i: usize, out: *mut u8, cap: usize) -> u32 {
    let Some(name) = prepared(h).as_ref().ok().and_then(|h| h.p.columns().get(i)) else { return 0 };
    let b = name.as_bytes();
    let n = b.len().min(cap);
    unsafe { core::slice::from_raw_parts_mut(out, n) }.copy_from_slice(&b[..n]);
    n as u32
}

/// A column's kind as `col_kind` gives it (a NULL-literal column, whose
/// pages take their kind from their values, says float).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_col_kind(h: usize, i: usize) -> u32 {
    use facetful_engine::sql::binder::Ty;
    match prepared(h).as_ref().ok().and_then(|h| h.p.col_types().get(i)) {
        Some(Ty::Int) => 1,
        Some(Ty::Float | Ty::Null) => 2,
        Some(Ty::Bool) => 3,
        Some(Ty::Text) => 4,
        Some(Ty::Date) => 5,
        Some(Ty::Timestamp) => 6,
        None => 0,
    }
}

/// Rows `start..end` (clamped) as an outcome handle, read and freed like a
/// query's. `cols_ptr..cols_len`: the columns wanted, names separated by
/// NUL, in that order (`all_cols` != 0: every column). `flags` as
/// `query_run_opts` takes them.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_page(
    h: usize,
    start: u32,
    end: u32,
    cols_ptr: *const u8,
    cols_len: usize,
    all_cols: u32,
    flags: u32,
) -> usize {
    let run = || -> Result<Outcome, String> {
        let h = prepared(h).as_ref().map_err(|e| e.clone())?;
        let table = prepared_table(h)?;
        let names = core::str::from_utf8(unsafe { core::slice::from_raw_parts(cols_ptr, cols_len) })
            .map_err(|_| "column names are not valid UTF-8".to_string())?;
        let names: Vec<&str> = if cols_len == 0 { Vec::new() } else { names.split('\0').collect() };
        let r = h.p.page(table, start as usize, end as usize, (all_cols == 0).then_some(names.as_slice()))?;
        let (sg, tg) = (r.scanned_groups as u32, r.total_groups as u32);
        Ok(match columnize(r, flags & 1 != 0, flags & 2 != 0) {
            Outcome::Ok { cols, rows, .. } => Outcome::Ok { cols, rows, scanned: sg, total: tg },
            e => e,
        })
    };
    Box::into_raw(Box::new(run().unwrap_or_else(Outcome::Err))) as usize
}

/// Re-order the result by `order` (the text after ORDER BY; empty: none).
/// Returns 0, or an error outcome handle (the result is then as it was).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_sort(h: usize, order_ptr: *const u8, order_len: usize) -> usize {
    let run = || -> Result<(), String> {
        let h = prepared(h).as_mut().map_err(|e| e.clone())?;
        let table = prepared_table(h)?;
        let order = core::str::from_utf8(unsafe { core::slice::from_raw_parts(order_ptr, order_len) })
            .map_err(|_| "ORDER BY is not valid UTF-8".to_string())?;
        h.p.sort(table, order, &mut WasmCatalog { base: h.table })
    };
    match run() {
        Ok(()) => 0,
        Err(e) => Box::into_raw(Box::new(Outcome::Err(e))) as usize,
    }
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn prepared_free(h: usize) {
    drop(unsafe { Box::from_raw(h as *mut PreparedOutcome) });
}

// ---------------- baseline compiler (Parquet transcode path) ----------------

#[cfg(feature = "write")]
mod compile_exports {
// JS reads Parquet (hyparquet in the worker), marshals raw typed columns in,
// and this compiles them into a .facetful image — the exact same code path as
// the native CLI's convert, so browser-built and CLI-built images can't drift.

use facetful_engine::format::compile::{self, InCol};

pub struct CompileBuilder {
    names: Vec<String>,
    cols: Vec<InCol>,
    rows: usize,
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn compile_begin(rows: u32) -> usize {
    Box::into_raw(Box::new(CompileBuilder {
        names: Vec::new(),
        cols: Vec::new(),
        rows: rows as usize,
    })) as usize
}

#[cfg_attr(feature = "small", optimize(size))]
fn read_str(ptr: *const u8, len: usize) -> String {
    let s = unsafe { core::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(s).into_owned()
}

/// validity: pointer to one byte per row (0 = null), or 0 for no nulls.
#[cfg_attr(feature = "small", optimize(size))]
fn read_validity(ptr: *const u8, rows: usize) -> Option<Vec<bool>> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { core::slice::from_raw_parts(ptr, rows) };
    if s.iter().all(|&b| b != 0) {
        None
    } else {
        Some(s.iter().map(|&b| b != 0).collect())
    }
}

/// Numeric column from f64 lanes. `kind`: 0 = float, 1 = int (narrowed to the
/// smallest type), 2 = date (days since epoch), 3 = timestamp (ms since epoch),
/// 4 = boolean (0 is false).
/// (Int64/timestamp values beyond 2^53 lose precision crossing this f64
/// boundary — acceptable for the baseline profile; the native CLI has no such
/// limit.)
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn compile_add_num(
    b: usize,
    name_ptr: *const u8,
    name_len: usize,
    data: *const f64,
    validity: *const u8,
    kind: u32,
) {
    let b = unsafe { &mut *(b as *mut CompileBuilder) };
    let lanes = unsafe { core::slice::from_raw_parts(data, b.rows) };
    b.names.push(read_str(name_ptr, name_len));
    let valid = read_validity(validity, b.rows);
    b.cols.push(match kind {
        1 => InCol::Int { v: lanes.iter().map(|&x| x as i64).collect(), valid },
        2 => InCol::Date { v: lanes.iter().map(|&x| x as i32).collect(), valid },
        3 => InCol::Timestamp { v: lanes.iter().map(|&x| x as i64).collect(), valid },
        4 => InCol::Bool { v: lanes.iter().map(|&x| x != 0.0).collect(), valid },
        _ => InCol::Float { v: lanes.to_vec(), valid },
    });
}

/// Text column as offsets (rows+1 u32s) + utf-8 blob; dict-vs-plain decided here.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn compile_add_text(
    b: usize,
    name_ptr: *const u8,
    name_len: usize,
    offsets: *const u32,
    bytes: *const u8,
    bytes_len: usize,
    validity: *const u8,
) {
    let b = unsafe { &mut *(b as *mut CompileBuilder) };
    let offs = unsafe { core::slice::from_raw_parts(offsets, b.rows + 1) };
    let blob = unsafe { core::slice::from_raw_parts(bytes, bytes_len) };
    b.names.push(read_str(name_ptr, name_len));
    let v = (0..b.rows)
        .map(|i| {
            String::from_utf8_lossy(&blob[offs[i] as usize..offs[i + 1] as usize]).into_owned()
        })
        .collect();
    b.cols.push(InCol::Text { v, valid: read_validity(validity, b.rows) });
}

/// Consume the builder, compile, return an image handle (0 = failure).
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn compile_finish(b: usize, group_target: u32) -> usize {
    let b = unsafe { Box::from_raw(b as *mut CompileBuilder) };
    match compile::compile(&b.names, b.cols, group_target) {
        Ok((image, _)) => Box::into_raw(Box::new(image)) as usize,
        Err(_) => 0,
    }
}
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_ptr(h: usize) -> *const u8 {
    unsafe { &*(h as *const Vec<u8>) }.as_ptr()
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_len(h: usize) -> usize {
    unsafe { &*(h as *const Vec<u8>) }.len()
}

// ---------------- packing and splitting (the facetful command) ----------------

#[cfg(feature = "publish")]
mod pack_exports {
// Publishing steps, which only the facetful command runs: they are in its
// own build (the `publish` feature, facetful_cli.wasm) and in neither build
// a page loads. The unpacker a page needs is in the loader (`load_push`,
// `table_open`), whatever the features.

use facetful_engine::format::{pack, packed};
use std::sync::Mutex;

/// Why the last call here returned 0.
static ERROR: Mutex<String> = Mutex::new(String::new());

#[cfg_attr(feature = "small", optimize(size))]
fn done(r: Result<Vec<u8>, facetful_engine::format::FormatError>) -> usize {
    match r {
        Ok(bytes) => Box::into_raw(Box::new(bytes)) as usize,
        Err(e) => {
            *ERROR.lock().unwrap() = e.to_string();
            0
        }
    }
}

#[cfg_attr(feature = "small", optimize(size))]
fn image(h: usize) -> &'static Vec<u8> {
    unsafe { &*(h as *const Vec<u8>) }
}

/// An image handle of `len` zero bytes for JS to fill through `image_ptr`
/// (a file read in, say). 0 when there is no memory for it.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_new(len: usize) -> usize {
    let mut v: Vec<u8> = Vec::new();
    if v.try_reserve_exact(len).is_err() {
        *ERROR.lock().unwrap() = "not enough memory for the image".into();
        return 0;
    }
    v.resize(len, 0);
    Box::into_raw(Box::new(v)) as usize
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_is_packed(h: usize) -> u32 {
    packed::is_packed(image(h)) as u32
}

/// The packed form of an image, as a new handle; 0 with `image_error`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_pack(h: usize) -> usize {
    done(pack::pack(image(h)))
}

/// The image a packed one unpacks to, as a new handle; 0 with `image_error`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_unpack(h: usize) -> usize {
    done(packed::unpack(image(h)))
}

/// Each column's share of the packed image, for size reports: a count
/// (u32), that many lengths (u64 each), then the shares end to end.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_pack_shares(h: usize) -> usize {
    done(pack::pack_columns(image(h), pack::Opts::ALL).map(|shares| {
        let mut out = (shares.len() as u32).to_le_bytes().to_vec();
        shares.iter().for_each(|s| out.extend_from_slice(&(s.len() as u64).to_le_bytes()));
        shares.iter().for_each(|s| out.extend_from_slice(s));
        out
    }))
}

/// The image as the two parts of a split image (`facetful split`): the
/// columns named (separated by 0 bytes) go to the second part. One handle
/// laid out like `image_pack_shares`: a count of 2, two lengths, the parts.
/// `id` is the pair's split id, random and not 0.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_split(h: usize, names: *const u8, names_len: usize, id: u64) -> usize {
    split_named(h, names, names_len, id, false)
}

/// Like image_split, with the requested columns in the first download.
#[no_mangle]
pub extern "C" fn image_split_first(h: usize, names: *const u8, names_len: usize, id: u64) -> usize {
    split_named(h, names, names_len, id, true)
}

#[cfg_attr(feature = "small", optimize(size))]
fn split_named(h: usize, names: *const u8, names_len: usize, id: u64, first: bool) -> usize {
    let src: &[u8] = image(h);
    let names = String::from_utf8_lossy(unsafe { core::slice::from_raw_parts(names, names_len) }).into_owned();
    let cat = match facetful_engine::format::read::open(&src) {
        Ok(cat) => cat,
        Err(e) => return done(Err(e)),
    };
    let mut cols = Vec::new();
    for name in names.split('\0') {
        match cat.schema.columns.iter().position(|c| c.name == name) {
            Some(ci) => cols.push(ci),
            None => {
                *ERROR.lock().unwrap() = format!("the image has no column \"{name}\"");
                return 0;
            }
        }
    }
    if first {
        cols = (0..cat.schema.columns.len()).filter(|i| !cols.contains(i)).collect();
    }
    done(facetful_engine::format::split::split(&src, &cols, id | 1).map(|(a, b)| {
        let mut out = 2u32.to_le_bytes().to_vec();
        out.extend_from_slice(&(a.len() as u64).to_le_bytes());
        out.extend_from_slice(&(b.len() as u64).to_le_bytes());
        out.extend_from_slice(&a);
        out.extend_from_slice(&b);
        out
    }))
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_error(buf: *mut u8, cap: usize) -> usize {
    let e = ERROR.lock().unwrap();
    let n = e.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(e.as_ptr(), buf, n) };
    n
}
}

/// Open a table directly over a compiled image, consuming the handle
/// (no copy back out through JS just to load it again).
#[cfg(feature = "write")]
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_open_table(h: usize) -> usize {
    let image = *unsafe { Box::from_raw(h as *mut Vec<u8>) };
    match Table::open(Src::Mem(image)) {
        Ok(t) => Box::into_raw(Box::new(t)) as usize,
        Err(_) => 0,
    }
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn image_free(h: usize) {
    drop(unsafe { Box::from_raw(h as *mut Vec<u8>) });
}

// ---------------- streaming CSV conversion ----------------

#[cfg(feature = "publish")]
mod convert_exports {
//
// The sans-I/O converter (facetful_format::stream, design.sv d51) driven from
// JS: feed chunks for pass 1, `convert_pass2`, feed the same bytes again,
// drain finished groups with `convert_output_*` after each feed, `convert_finish`.
// Memory stays bounded whatever the file size; the JS side owns the reading
// (fs in Node, File.stream() in the browser) and the sink.

enum Phase {
    Sniff { sniffer: Option<facetful_engine::format::stream::Sniffer> },
    Encode { enc: facetful_engine::format::stream::Encoder, header_seen: bool },
    Done,
}

pub struct Converter {
    reader: facetful_engine::format::stream::CsvReader,
    phase: Phase,
    group_target: u32,
    /// an empty text cell is "" rather than NULL (convert_keep_empty_text)
    keep_empty_text: bool,
    pending: Vec<u8>,
    error: Option<String>,
    rows: u64,
    schema: Option<facetful_engine::format::Schema>,
    /// where the image's length goes in its header
    len_at: u64,
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_begin(group_target: u32) -> usize {
    Box::into_raw(Box::new(Converter {
        reader: facetful_engine::format::stream::CsvReader::new(),
        phase: Phase::Sniff { sniffer: None },
        group_target,
        keep_empty_text: false,
        pending: Vec::new(),
        error: None,
        rows: 0,
        schema: None,
        len_at: 0,
    })) as usize
}

/// An empty cell in a text column becomes "" rather than NULL. Call before
/// convert_pass2.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_keep_empty_text(h: usize) {
    converter(h).keep_empty_text = true;
}

#[cfg_attr(feature = "small", optimize(size))]
fn converter(h: usize) -> &'static mut Converter {
    unsafe { &mut *(h as *mut Converter) }
}

impl Converter {
    #[cfg_attr(feature = "small", optimize(size))]
    fn feed(&mut self, bytes: &[u8], end: bool) {
        if self.error.is_some() {
            return;
        }
        let Converter { reader, phase, error, .. } = self;
        let mut on_row = |row: &[String]| {
            if error.is_some() {
                return;
            }
            match phase {
                Phase::Sniff { sniffer } => match sniffer {
                    None => *sniffer = Some(facetful_engine::format::stream::Sniffer::new(row.to_vec())),
                    Some(s) => {
                        if let Err(e) = s.row(row) {
                            *error = Some(e);
                        }
                    }
                },
                Phase::Encode { enc, header_seen } => {
                    if !*header_seen {
                        *header_seen = true;
                        return;
                    }
                    if let Err(e) = enc.row(row) {
                        *error = Some(e);
                    }
                }
                Phase::Done => *error = Some("conversion already finished".into()),
            }
        };
        if end {
            reader.finish(&mut on_row);
        } else {
            reader.push(bytes, &mut on_row);
        }
        if let Phase::Encode { enc, .. } = &mut self.phase {
            self.pending.extend(enc.take_output());
            self.rows = enc.rows();
        }
    }
}

/// Feed a chunk (pass 1 or pass 2, by phase). Returns 0, or -1 with the
/// message in `convert_error`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_feed(h: usize, ptr: *const u8, len: usize) -> i32 {
    let c = converter(h);
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    c.feed(bytes, false);
    if c.error.is_some() { -1 } else { 0 }
}

/// End of pass 1: decide the plan, start encoding. Feed the same bytes again.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_pass2(h: usize) -> i32 {
    let c = converter(h);
    c.feed(&[], true);
    if c.error.is_some() {
        return -1;
    }
    let sniffer = match core::mem::replace(&mut c.phase, Phase::Done) {
        Phase::Sniff { sniffer: Some(s) } => s,
        Phase::Sniff { sniffer: None } => {
            c.error = Some("empty input".into());
            return -1;
        }
        _ => {
            c.error = Some("convert_pass2 called twice".into());
            return -1;
        }
    };
    match facetful_engine::format::stream::Encoder::new(sniffer.finish(), c.group_target) {
        Ok(mut enc) => {
            if c.keep_empty_text {
                enc.keep_empty_text();
            }
            c.schema = Some(enc.schema().clone());
            c.len_at = enc.len_offset();
            c.reader = facetful_engine::format::stream::CsvReader::new();
            c.phase = Phase::Encode { enc, header_seen: false };
            0
        }
        Err(e) => {
            c.error = Some(e);
            -1
        }
    }
}

/// End of pass 2: the last group and the footer land in the output.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_finish(h: usize) -> i32 {
    let c = converter(h);
    c.feed(&[], true);
    if c.error.is_some() {
        return -1;
    }
    match core::mem::replace(&mut c.phase, Phase::Done) {
        Phase::Encode { enc, .. } => {
            c.rows = enc.rows();
            match enc.finish() {
                Ok(tail) => {
                    c.pending.extend(tail);
                    0
                }
                Err(e) => {
                    c.error = Some(e);
                    -1
                }
            }
        }
        _ => {
            c.error = Some("convert_finish before convert_pass2".into());
            -1
        }
    }
}

/// Where the image's length goes in its header (u64 LE): the output went
/// out a piece at a time, so the caller writes it there once it has it all.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_len_offset(h: usize) -> f64 {
    converter(h).len_at as f64
}

/// Bytes ready to be written; `convert_output_copy` copies and clears them.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_output_len(h: usize) -> u32 {
    converter(h).pending.len() as u32
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_output_copy(h: usize, dst: *mut u8) -> u32 {
    let c = converter(h);
    let n = c.pending.len();
    unsafe { core::ptr::copy_nonoverlapping(c.pending.as_ptr(), dst, n) };
    c.pending.clear();
    n as u32
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_rows(h: usize) -> f64 {
    converter(h).rows as f64
}

/// "name\tkind\n" per column, after `convert_pass2`.
#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_schema(h: usize, out: *mut u8, cap: usize) -> u32 {
    let c = converter(h);
    let Some(schema) = &c.schema else { return 0 };
    let text: String = schema
        .columns
        .iter()
        .zip(facetful_engine::format::compile::describe(schema))
        .map(|(col, kind)| format!("{}\t{kind}\n", col.name))
        .collect();
    let n = text.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(text.as_ptr(), out, n) };
    n as u32
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_error(h: usize, out: *mut u8, cap: usize) -> u32 {
    let msg = converter(h).error.clone().unwrap_or_default();
    let n = msg.len().min(cap);
    unsafe { core::ptr::copy_nonoverlapping(msg.as_ptr(), out, n) };
    n as u32
}

#[no_mangle]
#[cfg_attr(feature = "small", optimize(size))]
pub extern "C" fn convert_free(h: usize) {
    drop(unsafe { Box::from_raw(h as *mut Converter) });
}
}

/// A message into the page's buffer. One too long for it (it quotes the SQL)
/// loses its middle: the last line says whether DuckDB may run the query.
#[cfg_attr(feature = "small", optimize(size))]
fn copy_error(e: &str, out: *mut u8, cap: usize) -> u32 {
    let note = facetful_engine::sql::span::UNSUPPORTED;
    let tail = if e.len() > cap && e.ends_with(note) { note } else { "" };
    let mut head = e.len().min(cap - tail.len());
    while !e.is_char_boundary(head) {
        head -= 1;
    }
    let n = head + tail.len();
    let to = unsafe { core::slice::from_raw_parts_mut(out, n) };
    to[..head].copy_from_slice(&e.as_bytes()[..head]);
    to[head..].copy_from_slice(tail.as_bytes());
    n as u32
}
