//! Per-value scalar and temporal functions — the cold path behind computed lanes.

use super::*;

pub(super) const TEMPORAL_FNS: &[&str] =
    &["year", "month", "day", "quarter", "dayofweek", "weekday", "date_trunc", "hour", "minute", "second", "date", "timestamp", "strftime"];

/// The argument whose bound type disambiguates days-vs-ms for a temporal call.
pub(super) fn temporal_arg_index(name: &str) -> usize {
    if matches!(name, "strftime" | "date_trunc") { 1 } else { 0 }
}

use facetful_format::time;

/// Temporal functions need the *bound type* of their argument (Date = days,
/// Timestamp = ms share Val::Int), so they bypass scalar_fn's untyped Vals.
pub(super) fn temporal_fn(name: &str, aty: Ty, args: &[Val]) -> Val {
    let x = &args[temporal_arg_index(name)];
    if x.is_null() {
        return Val::Null;
    }
    // the temporal argument as (days, ms) where applicable
    let ms_of = |v: &Val| match (aty, v) {
        (Ty::Date, Val::Int(d)) => Some(d * time::MS_PER_DAY),
        (_, Val::Int(ms)) => Some(*ms),
        _ => None,
    };
    let days_of = |v: &Val| match (aty, v) {
        (Ty::Timestamp, Val::Int(ms)) => Some(ms.div_euclid(time::MS_PER_DAY)),
        (_, Val::Int(d)) => Some(*d),
        _ => None,
    };
    match name {
        "year" | "month" | "day" => {
            let Some(days) = days_of(x) else { return Val::Null };
            let (y, m, d) = time::civil_from_days(days);
            Val::Int(match name {
                "year" => y,
                "month" => m as i64,
                _ => d as i64,
            })
        }
        "quarter" => days_of(x).map_or(Val::Null, |d| Val::Int((time::civil_from_days(d).1 as i64 - 1) / 3 + 1)),
        // day 0 was a Thursday; 0 = Sunday
        "dayofweek" | "weekday" => days_of(x).map_or(Val::Null, |d| Val::Int((d + 4).rem_euclid(7))),
        "date_trunc" => {
            let (Val::Text(unit), Some(ms)) = (&args[0], ms_of(x)) else { return Val::Null };
            let days = ms.div_euclid(time::MS_PER_DAY);
            let (y, m, _) = time::civil_from_days(days);
            let start = match unit.as_str() {
                "year" => time::days_from_civil(y, 1, 1),
                "quarter" => time::days_from_civil(y, (m - 1) / 3 * 3 + 1, 1),
                "month" => time::days_from_civil(y, m, 1),
                "week" => days - (days + 3).rem_euclid(7), // Monday
                "day" => days,
                "hour" => return Val::Int(ms - ms.rem_euclid(3_600_000)),
                "minute" => return Val::Int(ms - ms.rem_euclid(60_000)),
                _ => return Val::Int(ms - ms.rem_euclid(1000)),
            };
            Val::Int(start * time::MS_PER_DAY)
        }
        "hour" | "minute" | "second" => {
            let Some(ms) = ms_of(x) else { return Val::Null };
            let t = ms.rem_euclid(time::MS_PER_DAY) / 1000;
            Val::Int(match name {
                "hour" => t / 3600,
                "minute" => t / 60 % 60,
                _ => t % 60,
            })
        }
        "date" => match x {
            Val::Text(s) => super::eval::text_when(s).map_or(Val::Null, |ms| Val::Int(ms.div_euclid(time::MS_PER_DAY))),
            _ => days_of(x).map(Val::Int).unwrap_or(Val::Null),
        },
        "timestamp" => match x {
            Val::Text(s) => super::eval::text_when(s).map_or(Val::Null, Val::Int),
            _ => ms_of(x).map(Val::Int).unwrap_or(Val::Null),
        },
        "strftime" => {
            let Val::Text(fmt) = &args[0] else { return Val::Null };
            let Some(ms) = ms_of(x) else { return Val::Null };
            let days = ms.div_euclid(time::MS_PER_DAY);
            let (y, m, d) = time::civil_from_days(days);
            let t = ms.rem_euclid(time::MS_PER_DAY) / 1000;
            let mut out = String::new();
            let mut it = fmt.chars();
            while let Some(c) = it.next() {
                if c != '%' {
                    out.push(c);
                    continue;
                }
                match it.next() {
                    Some('Y') => out.push_str(&format!("{y:04}")),
                    Some('m') => out.push_str(&format!("{m:02}")),
                    Some('d') => out.push_str(&format!("{d:02}")),
                    Some('H') => out.push_str(&format!("{:02}", t / 3600)),
                    Some('M') => out.push_str(&format!("{:02}", t / 60 % 60)),
                    Some('S') => out.push_str(&format!("{:02}", t % 60)),
                    Some('y') => out.push_str(&format!("{:02}", y.rem_euclid(100))),
                    Some('j') => out.push_str(&format!("{:03}", days - time::days_from_civil(y, 1, 1) + 1)),
                    Some(c @ ('b' | 'B')) => {
                        const MONTHS: [&str; 12] = [
                            "January", "February", "March", "April", "May", "June", "July", "August", "September",
                            "October", "November", "December",
                        ];
                        let m = MONTHS[m as usize - 1];
                        out.push_str(if c == 'b' { &m[..3] } else { m });
                    }
                    // casting to text: the milliseconds, when there are any
                    Some('\u{1}') => {
                        let f = ms.rem_euclid(1000);
                        if f != 0 {
                            out.push_str(format!(".{f:03}").trim_end_matches('0'));
                        }
                    }
                    Some('%') => out.push('%'),
                    Some(other) => {
                        out.push('%');
                        out.push(other);
                    }
                    None => out.push('%'),
                }
            }
            Val::text(out)
        }
        _ => unreachable!("not a temporal function: {name}"),
    }
}

/// One character to one character, as DuckDB maps case ("ß" up is "ẞ", and a
/// ligature stays itself).
fn upper(c: char) -> char {
    let mut u = c.to_uppercase();
    match (u.next(), u.next()) {
        (Some(x), None) => x,
        _ if c == 'ß' => 'ẞ',
        // ᾳ to ᾼ and its kin: Greek with an iota below
        _ if matches!(c as u32, 0x1f80..=0x1f87 | 0x1f90..=0x1f97 | 0x1fa0..=0x1fa7) => char::from_u32(c as u32 + 8).unwrap_or(c),
        _ if matches!(c as u32, 0x1fb3 | 0x1fc3 | 0x1ff3) => char::from_u32(c as u32 + 9).unwrap_or(c),
        _ => c,
    }
}
fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// scalar function on materialized values — cold path + grouped-context eval
pub(super) fn scalar_fn(name: &str, args: &[Val]) -> Val {
    match name {
        "isnull" => Val::Bool(args[0].is_null()),
        "coalesce" | "ifnull" => args.iter().find(|v| !v.is_null()).cloned().unwrap_or(Val::Null),
        "nullif" => {
            if args[0] == args[1] { Val::Null } else { args[0].clone() }
        }
        "trim" | "ltrim" | "rtrim" => match (&args[0], args.get(1)) {
            (Val::Text(s), sel) => {
                // default trims spaces only; 2-arg form trims
                // any character present in the second argument
                let set: Vec<char> = match sel {
                    None => vec![' '],
                    Some(Val::Text(c)) => c.chars().collect(),
                    _ => return Val::Null,
                };
                let f = |c: char| set.contains(&c);
                Val::text(match name {
                    "trim" => s.trim_matches(f),
                    "ltrim" => s.trim_start_matches(f),
                    _ => s.trim_end_matches(f),
                })
            }
            _ => Val::Null,
        },
        "replace" => match (&args[0], &args[1], &args[2]) {
            (Val::Text(s), Val::Text(from), Val::Text(to)) => {
                // empty needle: returns the input unchanged
                if from.is_empty() { Val::Text(s.clone()) } else { Val::text(s.replace(&**from, to)) }
            }
            _ => Val::Null,
        },
        "instr" => match (&args[0], &args[1]) {
            // 1-based character position of the first occurrence, 0 = absent
            (Val::Text(s), Val::Text(sub)) => match s.find(&**sub) {
                Some(byte) => Val::Int(s[..byte].chars().count() as i64 + 1),
                None => Val::Int(0),
            },
            _ => Val::Null,
        },
        "sign" => match args[0].as_f64() {
            Some(f) if f > 0.0 => Val::Int(1),
            Some(f) if f < 0.0 => Val::Int(-1),
            Some(_) => Val::Int(0),
            None => Val::Null,
        },
        "sqrt" | "exp" | "ln" | "pow" | "power" => {
            let (Some(a), b) = (args[0].as_f64(), args.get(1).and_then(|v| v.as_f64())) else {
                return Val::Null;
            };
            let r = match name {
                "sqrt" => a.sqrt(),
                "exp" => a.exp(),
                "ln" => {
                    if a <= 0.0 { return Val::Null } else { a.ln() } // the binder makes it an error
                }
                _ => match b {
                    Some(b) => a.powf(b),
                    None => return Val::Null,
                },
            };
            // sqrt(-1) is an error (the binder checks it); pow(-1, .5) is NaN
            match r.is_nan() {
                true if name == "sqrt" => Val::Null,
                true => Val::Float(f64::NAN),
                false => Val::Float(r),
            }
        }
        "in" => {
            let needle = &args[0];
            if needle.is_null() {
                return Val::Null;
            }
            let mut saw_null = false;
            for v in &args[1..] {
                match needle.eq_sql(v) {
                    Some(true) => return Val::Bool(true),
                    None => saw_null = true,
                    _ => {}
                }
            }
            if saw_null { Val::Null } else { Val::Bool(false) }
        }
        "between" => {
            let (x, lo, hi) = (args[0].clone(), args[1].clone(), args[2].clone());
            if x.is_null() || lo.is_null() || hi.is_null() {
                return Val::Null;
            }
            Val::Bool(
                x.cmp_sql(&lo) != core::cmp::Ordering::Less
                    && x.cmp_sql(&hi) != core::cmp::Ordering::Greater,
            )
        }
        "glob" => match (&args[0], &args[1]) {
            (Val::Text(s), Val::Text(p)) => {
                Val::Bool(super::eval::glob_match(&p.chars().collect::<Vec<_>>(), &s.chars().collect::<Vec<_>>()))
            }
            _ => Val::Null,
        },
        "greatest" | "least" => {
            let mut best = Val::Null;
            for v in args.iter().filter(|v| !v.is_null()) {
                let better = if name == "least" { core::cmp::Ordering::Less } else { core::cmp::Ordering::Greater };
                if best.is_null() || v.cmp_sql(&best) == better {
                    best = v.clone();
                }
            }
            best
        }
        "if" | "case" => {
            let mut i = 0;
            while i + 1 < args.len() {
                if matches!(args[i], Val::Bool(true)) {
                    return args[i + 1].clone();
                }
                i += 2;
            }
            if args.len() % 2 == 1 { args.last().unwrap().clone() } else { Val::Null }
        }
        // the binder made every argument text
        "concat" | "||" => {
            let mut out = String::new();
            for v in args {
                match v {
                    Val::Text(s) => out.push_str(s),
                    _ if name == "||" => return Val::Null,
                    _ => {}
                }
            }
            Val::text(out)
        }
        "lower" | "upper" => match &args[0] {
            Val::Text(s) => {
                Val::text(s.chars().map(if name == "lower" { lower } else { upper }).collect::<String>())
            }
            _ => Val::Null,
        },
        "length" => match &args[0] {
            Val::Text(s) => Val::Int(s.chars().count() as i64),
            _ => Val::Null,
        },
        "substr" => match &args[0] {
            Val::Text(s) => {
                let Val::Int(start) = args[1] else { return Val::Null };
                let len = match args.get(2) {
                    None => None,
                    Some(Val::Int(l)) => Some(*l),
                    Some(_) => return Val::Null,
                };
                Val::text(super::eval::substr_str(s, start, len))
            }
            _ => Val::Null,
        },
        "abs" => match &args[0] {
            Val::Int(i) => super::eval::whole(i.checked_abs()),
            Val::Float(f) => Val::Float(f.abs()),
            _ => Val::Null,
        },
        "round" if args.get(1).is_some_and(Val::is_null) => Val::Null,
        "floor" | "ceil" | "round" => match args[0].as_f64() {
            Some(f) => {
                let r = match name {
                    "floor" => f.floor(),
                    "ceil" => f.ceil(),
                    _ => {
                        let digits = args.get(1).and_then(Val::as_f64).unwrap_or(0.0).clamp(-400.0, 400.0) as i32;
                        let m = 10f64.powi(digits.abs());
                        let r = if digits < 0 { (f / m).round() * m } else { (f * m).round() / m };
                        // so many digits that the scaling overflowed: as it was,
                        // or nothing left of it
                        if r.is_finite() || !f.is_finite() { r } else if digits < 0 { 0.0 } else { f }
                    }
                };
                if matches!(args[0], Val::Int(_)) && name != "round" {
                    Val::Int(r as i64)
                } else {
                    Val::Float(r)
                }
            }
            None => Val::Null,
        },
        "int" => match &args[0] {
            Val::Int(i) => Val::Int(*i),
            Val::Float(f) if super::eval::fits_i64(*f) => Val::Int(f.round_ties_even() as i64),
            Val::Float(_) => Val::Null,
            Val::Text(s) => super::eval::text_int(s.trim()).map(Val::Int).unwrap_or(Val::Null),
            Val::Bool(b) => Val::Int(*b as i64),
            Val::Null => Val::Null,
        },
        "float" => match &args[0] {
            Val::Int(i) => Val::Float(*i as f64),
            Val::Float(f) => Val::Float(*f),
            Val::Text(s) => super::eval::text_float(s).map_or(Val::Null, Val::Float),
            Val::Bool(b) => Val::Float(*b as i64 as f64),
            Val::Null => Val::Null,
        },
        "text" => match &args[0] {
            Val::Null => Val::Null,
            Val::Text(s) => Val::Text(s.clone()),
            Val::Int(i) => Val::text(i.to_string()),
            Val::Float(f) => Val::text(crate::sql::binder::number_text(*f, true)),
            Val::Bool(b) => Val::text(if *b { "true" } else { "false" }),
        },
        other => unreachable!("unbound scalar function {other}"),
    }
}
