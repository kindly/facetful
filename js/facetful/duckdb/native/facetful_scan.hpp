// DuckDB reading .facetful images (crates/facetful-format) where they are:
// a table function over any source of bytes that can be read at an offset.
// Nothing here knows of the browser, so that it can be an extension too.
#pragma once
#include "duckdb.hpp"
#include "duckdb/common/types/uuid.hpp"
#include "duckdb/function/replacement_scan.hpp"
#include "duckdb/function/table_function.hpp"
#include "duckdb/parser/expression/constant_expression.hpp"
#include "duckdb/parser/expression/function_expression.hpp"
#include "duckdb/parser/parsed_data/create_table_function_info.hpp"
#include "duckdb/parser/tableref/table_function_ref.hpp"
#include "duckdb/planner/expression/bound_between_expression.hpp"
#include "duckdb/planner/expression/bound_columnref_expression.hpp"
#include "duckdb/planner/expression/bound_comparison_expression.hpp"
#include "duckdb/planner/expression/bound_conjunction_expression.hpp"
#include "duckdb/planner/expression/bound_constant_expression.hpp"
#include "duckdb/planner/operator/logical_get.hpp"
#include "duckdb/storage/statistics/base_statistics.hpp"
#include "duckdb/storage/statistics/numeric_stats.hpp"
#include <cstring>
#include <functional>
#include <list>
#include <map>

namespace facetful {
using namespace duckdb;

using Bytes = shared_ptr<vector<data_t>>;

struct Source {
	virtual ~Source() = default;
	virtual idx_t Size() = 0;
	virtual void ReadAt(idx_t offset, idx_t len, data_ptr_t to) = 0; // all of it, or throws
};

enum ColumnType : uint8_t { BOOL_BITS, INT8, INT16, INT32, INT64, FLOAT64, UTF8, DATE_DAYS, TIMESTAMP_MSEC };
static constexpr uint16_t DICTIONARY = 1, CODES_U8 = 4;

struct Column {
	string name;
	uint8_t type;
	uint16_t flags;
	idx_t dict_offsets = 0, dict_bytes = 0; // where the dictionary is
	uint32_t dict_offsets_len = 0, dict_bytes_len = 0;
	bool dict() const {
		return flags & DICTIONARY;
	}
	LogicalType Type() const {
		switch (type) {
		case BOOL_BITS: return LogicalType::BOOLEAN;
		case FLOAT64: return LogicalType::DOUBLE;
		case UTF8: return LogicalType::VARCHAR;
		case DATE_DAYS: return LogicalType::DATE;
		case TIMESTAMP_MSEC: return LogicalType::TIMESTAMP;
		default: return LogicalType::BIGINT;
		}
	}
	idx_t Width() const {
		static constexpr idx_t W[] = {0, 1, 2, 4, 8, 8, 0, 4, 8};
		return W[type];
	}
};

struct Segments {
	uint32_t nulls;
	uint32_t len[3];
	uint8_t stats; // 0 none, 1 int, 2 float
	int64_t imin, imax;
	double fmin, fmax;
	idx_t at; // the first one's offset
};

struct Group {
	idx_t first_row, rows;
	vector<Segments> cols;
};

struct Cursor {
	const_data_ptr_t p, end;
	template <class T>
	T Get() {
		if ((idx_t)(end - p) < sizeof(T)) throw InvalidInputException("facetful image: truncated");
		T v;
		memcpy(&v, p, sizeof(T));
		p += sizeof(T);
		return v;
	}
	string Text(idx_t n) {
		if ((idx_t)(end - p) < n) throw InvalidInputException("facetful image: truncated");
		string s((const char *)p, n);
		p += n;
		return s;
	}
};

static idx_t Pad(idx_t n) {
	return (n + 7) & ~idx_t(7);
}

// An open image: its catalog, the dictionaries read so far, and the segments
// read last, up to `budget` bytes.
struct Image {
	unique_ptr<Source> source;
	vector<Column> columns;
	vector<Group> groups;
	idx_t rows = 0;
	string id = UUID::ToString(UUID::GenerateRandomUUID());
	vector<buffer_ptr<VectorChildBuffer>> dicts;
	idx_t budget = 0, held = 0, bytes_read = 0, reads = 0;
	std::list<std::pair<idx_t, Bytes>> recent;
	std::map<idx_t, std::list<std::pair<idx_t, Bytes>>::iterator> segments;

	explicit Image(unique_ptr<Source> s) : source(std::move(s)) {
		idx_t size = source->Size();
		if (size < 24) throw InvalidInputException("not a .facetful image");
		auto head = Read(0, MinValue<idx_t>(size, 65536));
		Cursor c {head->data(), head->data() + head->size()};
		if (c.Text(4) != "FCT1") throw InvalidInputException("not a .facetful image");
		idx_t header_len = c.Get<uint32_t>();
		if (header_len > head->size()) { // many columns, or long names
			head = Read(0, header_len);
			c = {head->data() + 8, head->data() + head->size()};
		}
		auto version = c.Get<uint16_t>();
		if (version != 1) throw InvalidInputException(version == 2 ? "a packed facetful image: unpack it first" : "facetful image: unknown version");
		c.Get<uint16_t>();
		c.Get<uint32_t>();
		idx_t ncols = c.Get<uint16_t>();
		idx_t ndict = 0;
		for (idx_t i = 0; i < ncols; i++) {
			Column col;
			col.name = c.Text(c.Get<uint16_t>());
			col.type = c.Get<uint8_t>();
			col.flags = c.Get<uint16_t>();
			if (col.type > TIMESTAMP_MSEC || (col.flags & ~(DICTIONARY | CODES_U8)) || (col.dict() && col.type != UTF8)) {
				throw InvalidInputException("facetful image: a column of an unknown type");
			}
			ndict += col.dict();
			columns.push_back(std::move(col));
		}
		dicts.resize(ncols);
		idx_t at = header_len;
		if (ndict) {
			auto lens = Read(at, Pad(ndict * 8));
			Cursor l {lens->data(), lens->data() + lens->size()};
			at += lens->size();
			for (auto &col : columns) {
				if (!col.dict()) continue;
				col.dict_offsets_len = l.Get<uint32_t>();
				col.dict_bytes_len = l.Get<uint32_t>();
				col.dict_offsets = at;
				col.dict_bytes = at + col.dict_offsets_len;
				at = col.dict_bytes + col.dict_bytes_len;
			}
		}
		auto tail = Read(size - 8, 8);
		idx_t footer_len = Load<uint32_t>(tail->data());
		if (memcmp(tail->data() + 4, "FCT1", 4) || footer_len + 8 > size) throw InvalidInputException("facetful image: truncated");
		auto foot = Read(size - 8 - footer_len, footer_len);
		Cursor f {foot->data(), foot->data() + foot->size()};
		idx_t total = f.Get<uint64_t>();
		idx_t ngroups = f.Get<uint32_t>();
		idx_t group_header = Pad(4 + ncols * 16);
		for (idx_t g = 0; g < ngroups; g++) {
			Group group;
			idx_t seg = f.Get<uint64_t>();
			if (seg > size) throw InvalidInputException("facetful image: truncated");
			seg += group_header;
			group.first_row = rows;
			group.rows = f.Get<uint32_t>();
			for (idx_t i = 0; i < ncols; i++) {
				Segments s;
				s.at = seg;
				s.nulls = f.Get<uint32_t>();
				for (auto &len : s.len) {
					len = f.Get<uint32_t>();
					seg += len;
				}
				s.stats = f.Get<uint8_t>();
				auto a = f.Get<uint64_t>(), b = f.Get<uint64_t>();
				memcpy(&s.imin, &a, 8), memcpy(&s.imax, &b, 8);
				memcpy(&s.fmin, &a, 8), memcpy(&s.fmax, &b, 8);
				Check(columns[i], s, group.rows);
				group.cols.push_back(s);
			}
			if (seg > size) throw InvalidInputException("facetful image: truncated");
			rows += group.rows;
			groups.push_back(std::move(group));
		}
		if (rows != total) throw InvalidInputException("facetful image: its groups do not hold its rows");
	}

	// The lengths a scan relies on.
	static void Check(const Column &c, const Segments &s, idx_t n) {
		idx_t need = c.type == BOOL_BITS ? (n + 7) / 8 : c.type != UTF8 ? n * c.Width() : c.dict() ? n * (c.flags & CODES_U8 ? 1 : 2) : (n + 1) * 4;
		if (s.len[0] < need || (s.nulls && s.len[2] < (n + 7) / 8)) throw InvalidInputException("facetful image: a segment of '%s' is short", c.name);
	}

	Bytes Read(idx_t at, idx_t len) {
		if (at > source->Size() || len > source->Size() - at) throw InvalidInputException("facetful image: truncated");
		auto b = make_shared_ptr<vector<data_t>>(len);
		if (len) source->ReadAt(at, len, b->data());
		bytes_read += len;
		reads++;
		return b;
	}

	Bytes Segment(idx_t at, idx_t len) {
		if (!len) return make_shared_ptr<vector<data_t>>();
		auto have = segments.find(at);
		if (have != segments.end()) {
			// what a scan relies on is the length it asked for
			if (have->second->second->size() != len) throw InvalidInputException("facetful image: two segments overlap");
			recent.splice(recent.begin(), recent, have->second);
			return have->second->second;
		}
		auto b = Read(at, len);
		if (len <= budget) {
			while (held + len > budget) {
				held -= recent.back().second->size();
				segments.erase(recent.back().first);
				recent.pop_back();
			}
			recent.emplace_front(at, b);
			segments[at] = recent.begin();
			held += len;
		}
		return b;
	}

	// The column's values once, and a NULL after them.
	const buffer_ptr<VectorChildBuffer> &Dictionary(idx_t i);
};

struct Holder : public VectorBuffer {
	Bytes bytes;
	explicit Holder(Bytes b) : VectorBuffer(VectorBufferType::OPAQUE_BUFFER), bytes(std::move(b)) {
	}
};

inline const buffer_ptr<VectorChildBuffer> &Image::Dictionary(idx_t i) {
	auto &dict = dicts[i];
	if (dict) return dict;
	auto &c = columns[i];
	auto offsets = Read(c.dict_offsets, c.dict_offsets_len);
	auto bytes = Read(c.dict_bytes, c.dict_bytes_len);
	auto o = (const uint32_t *)offsets->data();
	idx_t n = 0; // the zeros it is padded with do not rise
	while ((n + 2) * 4 <= offsets->size() && o[n + 1] >= o[n]) n++;
	// (an empty last value and a zero of padding look alike only when every value is empty)
	dict = DictionaryVector::CreateReusableDictionary(LogicalType::VARCHAR, n + 1);
	auto &v = dict->data;
	auto s = FlatVector::GetData<string_t>(v);
	for (idx_t k = 0; k < n; k++) {
		if (o[k + 1] > bytes->size()) throw InvalidInputException("facetful image: a dictionary is damaged");
		s[k] = string_t((const char *)bytes->data() + o[k], o[k + 1] - o[k]);
	}
	s[n] = string_t();
	FlatVector::Validity(v).Resize(n + 1);
	FlatVector::Validity(v).SetInvalid(n);
	StringVector::AddBuffer(v, make_buffer<Holder>(bytes));
	return dict;
}

// `column <compare> value`, which every row wanted fulfils.
struct Bound {
	idx_t column;
	ExpressionType compare;
	Value value;
};

struct ScanData : public TableFunctionData {
	shared_ptr<Image> image;
	vector<Bound> bounds;

	unique_ptr<FunctionData> Copy() const override {
		auto d = make_uniq<ScanData>();
		d->image = image;
		d->bounds = bounds;
		return std::move(d);
	}
	bool Equals(const FunctionData &o) const override {
		auto &other = o.Cast<ScanData>();
		if (image != other.image || bounds.size() != other.bounds.size()) return false;
		for (idx_t i = 0; i < bounds.size(); i++) {
			auto &a = bounds[i], &b = other.bounds[i];
			if (a.column != b.column || a.compare != b.compare || a.value != b.value) return false;
		}
		return true;
	}

	bool Skips(const Group &g) const {
		for (auto &b : bounds) {
			auto &s = g.cols[b.column];
			if (!g.rows || s.nulls == g.rows) return true; // no NULL fulfils a comparison
			switch (s.stats) {
			case 1:
				if (Outside<int64_t>(b, s.imin, s.imax, false)) return true;
				break;
			case 2:
				// NaN is above every number in DuckDB and not in the statistics
				if (Outside<double>(b, s.fmin, s.fmax, true)) return true;
				break;
			default: break;
			}
		}
		return false;
	}

private:
	template <class T>
	static T Constant(const Value &v) {
		switch (v.type().id()) {
		case LogicalTypeId::DATE: return (T)v.GetValueUnsafe<date_t>().days;
		case LogicalTypeId::BIGINT: return (T)v.GetValueUnsafe<int64_t>();
		default: return (T)v.GetValueUnsafe<double>();
		}
	}
	template <class T>
	static bool Outside(const Bound &b, T min, T max, bool open_above) {
		T v;
		if (b.value.type().id() == LogicalTypeId::TIMESTAMP) {
			// statistics are whole ms: compare in ms, a ms of slack each side
			auto us = b.value.GetValueUnsafe<timestamp_t>().value;
			if (us == NumericLimits<int64_t>::Maximum() || us == -NumericLimits<int64_t>::Maximum()) return false;
			int64_t ms = us / 1000;
			switch (b.compare) {
			case ExpressionType::COMPARE_EQUAL: return (int64_t)max < ms - 1 || (int64_t)min > ms + 1;
			case ExpressionType::COMPARE_LESSTHAN:
			case ExpressionType::COMPARE_LESSTHANOREQUALTO: return (int64_t)min > ms + 1;
			default: return (int64_t)max < ms - 1;
			}
		}
		v = Constant<T>(b.value);
		if (v != v) return false;
		switch (b.compare) {
		case ExpressionType::COMPARE_EQUAL: return v < min || v > max;
		case ExpressionType::COMPARE_LESSTHAN: return min >= v;
		case ExpressionType::COMPARE_LESSTHANOREQUALTO: return min > v;
		case ExpressionType::COMPARE_GREATERTHAN: return !open_above && max <= v;
		default: return !open_above && max < v;
		}
	}
};

using Find = std::function<shared_ptr<Image>(const string &)>;
struct ScanInfo : public TableFunctionInfo {
	Find find;
};

static unique_ptr<FunctionData> Bind(ClientContext &, TableFunctionBindInput &in, vector<LogicalType> &types, vector<string> &names) {
	auto d = make_uniq<ScanData>();
	auto name = in.inputs[0].GetValue<string>();
	d->image = in.info->Cast<ScanInfo>().find(name);
	if (!d->image) throw BinderException("no facetful image is open as '%s'", name);
	for (auto &c : d->image->columns) {
		types.push_back(c.Type());
		names.push_back(c.name);
	}
	return std::move(d);
}

static void AddBounds(LogicalGet &get, ScanData &d, const Expression &e, string &said) {
	auto add = [&](const Expression &column, ExpressionType compare, const Expression &value) {
		if (column.GetExpressionClass() != ExpressionClass::BOUND_COLUMN_REF || value.GetExpressionClass() != ExpressionClass::BOUND_CONSTANT) return;
		auto &ref = column.Cast<BoundColumnRefExpression>();
		auto &v = value.Cast<BoundConstantExpression>().value;
		if (ref.binding.table_index != get.table_index || ref.depth || v.IsNull()) return;
		auto &id = get.GetColumnIds()[ref.binding.column_index];
		if (id.IsVirtualColumn()) return;
		auto &c = d.image->columns[id.GetPrimaryIndex()];
		if (c.type == UTF8 || c.type == BOOL_BITS || v.type() != c.Type()) return;
		d.bounds.push_back({id.GetPrimaryIndex(), compare, v});
		said += (said.empty() ? "" : " AND ") + c.name + " " + ExpressionTypeToOperator(compare) + " " + v.ToSQLString();
	};
	switch (e.GetExpressionClass()) {
	case ExpressionClass::BOUND_CONJUNCTION:
		if (e.GetExpressionType() == ExpressionType::CONJUNCTION_AND) {
			for (auto &child : e.Cast<BoundConjunctionExpression>().children) AddBounds(get, d, *child, said);
		}
		break;
	case ExpressionClass::BOUND_BETWEEN: {
		auto &b = e.Cast<BoundBetweenExpression>();
		add(*b.input, b.LowerComparisonType(), *b.lower);
		add(*b.input, b.UpperComparisonType(), *b.upper);
		break;
	}
	case ExpressionClass::BOUND_COMPARISON: {
		auto &c = e.Cast<BoundComparisonExpression>();
		switch (e.GetExpressionType()) {
		case ExpressionType::COMPARE_EQUAL:
		case ExpressionType::COMPARE_LESSTHAN:
		case ExpressionType::COMPARE_LESSTHANOREQUALTO:
		case ExpressionType::COMPARE_GREATERTHAN:
		case ExpressionType::COMPARE_GREATERTHANOREQUALTO:
			add(*c.left, e.GetExpressionType(), *c.right);
			add(*c.right, FlipComparisonExpression(e.GetExpressionType()), *c.left);
			break;
		default: break;
		}
		break;
	}
	default: break;
	}
}

// Row groups no wanted row is in are skipped; the filters stay for DuckDB.
static void Pushdown(ClientContext &, LogicalGet &get, FunctionData *data, vector<unique_ptr<Expression>> &filters) {
	auto &d = data->Cast<ScanData>();
	string said = get.extra_info.file_filters;
	for (auto &f : filters) AddBounds(get, d, *f, said);
	// also what tells two scans of one image apart: DuckDB runs equal parts of
	// a plan once, and compares them by what they serialize to
	get.extra_info.file_filters = said;
}

static unique_ptr<BaseStatistics> Statistics(ClientContext &, const FunctionData *data, column_t column) {
	auto &d = data->Cast<ScanData>();
	if (IsVirtualColumn(column)) return nullptr;
	auto &c = d.image->columns[column];
	bool numbers = c.type != UTF8 && c.type != BOOL_BITS && c.type != FLOAT64;
	idx_t nulls = 0;
	int64_t min = NumericLimits<int64_t>::Maximum(), max = NumericLimits<int64_t>::Minimum();
	for (auto &g : d.image->groups) {
		auto &s = g.cols[column];
		nulls += s.nulls;
		if (s.nulls == g.rows) continue;
		numbers = numbers && s.stats == 1;
		min = MinValue(min, s.imin);
		max = MaxValue(max, s.imax);
	}
	auto out = BaseStatistics::CreateUnknown(c.Type());
	if (nulls == 0) out.SetHasNoNull();
	if (numbers && min <= max) {
		if (c.type == DATE_DAYS) {
			NumericStats::SetMin(out, Value::DATE(date_t((int32_t)min)));
			NumericStats::SetMax(out, Value::DATE(date_t((int32_t)max)));
		} else if (c.type != TIMESTAMP_MSEC) {
			NumericStats::SetMin(out, Value::BIGINT(min));
			NumericStats::SetMax(out, Value::BIGINT(max));
		}
	}
	return out.ToUnique();
}

static unique_ptr<NodeStatistics> Cardinality(ClientContext &, const FunctionData *data) {
	idx_t n = data->Cast<ScanData>().image->rows;
	return make_uniq<NodeStatistics>(n, n);
}

static virtual_column_map_t VirtualColumns(ClientContext &, optional_ptr<FunctionData>) {
	virtual_column_map_t v;
	v.insert({COLUMN_IDENTIFIER_ROW_ID, TableColumn("rowid", LogicalType::BIGINT)});
	v.insert({COLUMN_IDENTIFIER_EMPTY, TableColumn("", LogicalType::BOOLEAN)});
	return v;
}

struct Scan : public GlobalTableFunctionState {
	vector<column_t> columns;
	idx_t group = 0, row = 0;
	bool ready = false;
	struct Held {
		Bytes a, b, valid;
	};
	vector<Held> held; // of the group being read
	idx_t MaxThreads() const override {
		return 1;
	}
};

static unique_ptr<GlobalTableFunctionState> Init(ClientContext &, TableFunctionInitInput &in) {
	auto s = make_uniq<Scan>();
	s->columns = in.column_ids;
	s->held.resize(s->columns.size());
	return std::move(s);
}

template <class FROM>
static void Widen(const Bytes &from, idx_t at, idx_t n, Vector &out) {
	auto in = (const FROM *)from->data() + at;
	auto to = FlatVector::GetData<int64_t>(out);
	for (idx_t i = 0; i < n; i++) to[i] = in[i];
}

static void Fill(Image &image, idx_t column, const Group &g, const Scan::Held &h, idx_t at, idx_t n, Vector &out) {
	auto &c = image.columns[column];
	auto valid = [&](idx_t i) {
		return !h.valid || ((*h.valid)[(at + i) >> 3] >> ((at + i) & 7) & 1);
	};
	if (c.dict()) {
		auto &dict = image.Dictionary(column);
		sel_t null = (sel_t)dict->size.GetIndex() - 1;
		SelectionVector sel(n);
		bool narrow = c.flags & CODES_U8;
		for (idx_t i = 0; i < n; i++) {
			sel_t code = narrow ? (*h.a)[at + i] : ((const uint16_t *)h.a->data())[at + i];
			sel.set_index(i, valid(i) && code < null ? code : null);
		}
		out.Dictionary(dict, sel);
		return;
	}
	if (h.valid) {
		// `at` is a multiple of the vector size, so of 64
		auto &mask = FlatVector::Validity(out);
		mask.Initialize(STANDARD_VECTOR_SIZE);
		memcpy(mask.GetData(), h.valid->data() + at / 8, (n + 7) / 8);
	}
	switch (c.type) {
	case BOOL_BITS: {
		auto to = FlatVector::GetData<bool>(out);
		for (idx_t i = 0; i < n; i++) to[i] = (*h.a)[(at + i) >> 3] >> ((at + i) & 7) & 1;
		break;
	}
	case INT8: Widen<int8_t>(h.a, at, n, out); break;
	case INT16: Widen<int16_t>(h.a, at, n, out); break;
	case INT32: Widen<int32_t>(h.a, at, n, out); break;
	case INT64: case FLOAT64: memcpy(FlatVector::GetData(out), h.a->data() + at * 8, n * 8); break;
	case DATE_DAYS: memcpy(FlatVector::GetData(out), h.a->data() + at * 4, n * 4); break;
	case TIMESTAMP_MSEC: {
		auto in = (const int64_t *)h.a->data() + at;
		auto to = FlatVector::GetData<int64_t>(out);
		for (idx_t i = 0; i < n; i++) to[i] = valid(i) ? in[i] * 1000 : 0;
		break;
	}
	default: {
		auto o = (const uint32_t *)h.a->data() + at;
		auto to = FlatVector::GetData<string_t>(out);
		for (idx_t i = 0; i < n; i++) {
			if (!valid(i)) continue;
			if (o[i + 1] < o[i] || o[i + 1] > h.b->size()) throw InvalidInputException("facetful image: a text segment of '%s' is damaged", c.name);
			to[i] = string_t((const char *)h.b->data() + o[i], o[i + 1] - o[i]);
		}
		// the text stays where it was read, for as long as the vector does
		StringVector::AddBuffer(out, make_buffer<Holder>(h.b));
	}
	}
}

static void Next(ClientContext &, TableFunctionInput &in, DataChunk &out) {
	auto &d = in.bind_data->Cast<ScanData>();
	auto &s = in.global_state->Cast<Scan>();
	auto &image = *d.image;
	while (s.group < image.groups.size() && (s.row >= image.groups[s.group].rows || (!s.row && d.Skips(image.groups[s.group])))) {
		s.group++;
		s.row = 0;
		s.ready = false;
	}
	if (s.group >= image.groups.size()) return;
	auto &g = image.groups[s.group];
	if (!s.ready) {
		for (idx_t i = 0; i < s.columns.size(); i++) {
			s.held[i] = {};
			if (IsVirtualColumn(s.columns[i])) continue;
			auto &seg = g.cols[s.columns[i]];
			s.held[i].a = image.Segment(seg.at, seg.len[0]);
			s.held[i].b = image.Segment(seg.at + seg.len[0], seg.len[1]);
			if (seg.nulls) s.held[i].valid = image.Segment(seg.at + seg.len[0] + seg.len[1], seg.len[2]);
		}
		s.ready = true;
	}
	idx_t n = MinValue<idx_t>(STANDARD_VECTOR_SIZE, g.rows - s.row);
	for (idx_t i = 0; i < s.columns.size(); i++) {
		auto &v = out.data[i];
		if (s.columns[i] == COLUMN_IDENTIFIER_ROW_ID) {
			v.Sequence((int64_t)(g.first_row + s.row), 1, n);
		} else if (IsVirtualColumn(s.columns[i])) {
			v.SetVectorType(VectorType::CONSTANT_VECTOR);
			ConstantVector::SetNull(v, true);
		} else {
			Fill(image, s.columns[i], g, s.held[i], s.row, n, v);
		}
	}
	out.SetCardinality(n);
	s.row += n;
}

struct ReplaceData : public ReplacementScanData {
	Find find;
};

// `from plants`, when no table is called that and an image is.
static unique_ptr<TableRef> Replace(ClientContext &, ReplacementScanInput &in, optional_ptr<ReplacementScanData> data) {
	if (!in.catalog_name.empty() || !(in.schema_name.empty() || in.schema_name == "main")) return nullptr;
	if (!data->Cast<ReplaceData>().find(in.table_name)) return nullptr;
	auto ref = make_uniq<TableFunctionRef>();
	vector<unique_ptr<ParsedExpression>> args;
	args.push_back(make_uniq<ConstantExpression>(Value(in.table_name)));
	ref->function = make_uniq<FunctionExpression>("read_facetful", std::move(args));
	ref->alias = in.table_name;
	return std::move(ref);
}

static void Register(Connection &con, Find find) {
	TableFunction f("read_facetful", {LogicalType::VARCHAR}, Next, Bind, Init);
	f.projection_pushdown = true;
	f.pushdown_complex_filter = Pushdown;
	f.statistics = Statistics;
	f.cardinality = Cardinality;
	f.get_virtual_columns = VirtualColumns;
	auto info = make_shared_ptr<ScanInfo>();
	info->find = find;
	f.function_info = std::move(info);
	con.BeginTransaction();
	CreateTableFunctionInfo create(f);
	Catalog::GetSystemCatalog(*con.context).CreateTableFunction(*con.context, create);
	con.Commit();
	auto data = make_uniq<ReplaceData>();
	data->find = find;
	DBConfig::GetConfig(*con.context).replacement_scans.emplace_back(Replace, std::move(data));
}
} // namespace facetful
