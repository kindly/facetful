"""Random queries over edges.csv, one a line, for the `random_sql` test:
    python3 fuzz.py 2000 7 > /tmp/q.sql && FACETFUL_SQL=/tmp/q.sql cargo test --test duckdb_differential random"""
import random
import sys

count, seed = int(sys.argv[1]), int(sys.argv[2])
R = random.Random(seed)
c = R.choice


def num(d):
    if d <= 0 or R.random() < 0.3:
        return c(["n", "n", "n", "id", "mw", "mw", "2", "3", "-1", "0", "2.5", "7", "2.5e0", "1::double", "(0/0)", "100::tinyint", "7::bigint", "id::int", "null::int", "null::double"])
    a, b = num(d - 1), num(d - 1)
    return c([
        f"({a} + {b})", f"({a} - {b})", f"({a} * {c(['2', '3', '-1', '0.5'])})", f"({a} / {b})", f"({a} // {b})",
        f"({a} % {b})", f"-({a})", f"abs({a})", f"coalesce({a}, {b})", f"nullif({a}, {b})", f"greatest({a}, {b})",
        f"least({a}, {b})", f"case when {boo(d - 1)} then {a} else {b} end", f"case when {boo(d - 1)} then {a} end",
        f"if({boo(d - 1)}, {a}, {b})", f"length({text(d - 1)})", f"round({a})", f"round({a}, 1)", f"floor({a})",
        f"ceil({a})", f"sign({a})", f"year({date(d - 1)})", f"month({date(d - 1)})", f"dayofweek({date(d - 1)})",
        f"instr({text(d - 1)}, 'a')", f"({date(d - 1)} - {date(d - 1)})", f"n::double", f"try_cast({text(d - 1)} as int)",
        f"try_cast({a} as smallint)", f"hour(ts)",
    ])


def text(d):
    if d <= 0 or R.random() < 0.3:
        return c(["name", "kind", "kind", "'a'", "''", "'Coal'", "null::text"])
    a, b = text(d - 1), text(d - 1)
    return c([
        f"({a} || {b})", f"concat({a}, {b})", f"upper({a})", f"lower({a})", f"trim({a})",
        f"substr({a}, {R.randint(-4, 5)})", f"substr({a}, {R.randint(-4, 5)}, {R.randint(-3, 4)})", f"left({a}, 2)", f"right({a}, 2)",
        f"replace({a}, 'a', {b})", f"coalesce({a}, {b})", f"({c(['n', 'id', 'd', 'ts', 'mw'])})::text", f"greatest({a}, {b})",
        f"case when {boo(d - 1)} then {a} else {b} end", f"nullif({a}, {b})", f"strftime({date(d - 1)}, '%Y-%m')",
        f"ltrim({a}, 'aC')", f"case {a} when {b} then 'x' else {b} end",
    ])


def date(d):
    if d <= 0 or R.random() < 0.6:
        return c(["d", "d", "DATE '2020-06-15'"])
    return c([f"({date(d - 1)} + {R.randint(-40, 40)})", "ts::date", f"date_trunc('{c(['month', 'week', 'year', 'quarter'])}', d)::date",
              f"coalesce(d, {date(d - 1)})", f"greatest(d, {date(d - 1)})"])


def boo(d):
    if d > 0 and R.random() < 0.4:
        a, b = boo(d - 1), boo(d - 1)
        return c([f"({a} and {b})", f"({a} or {b})", f"(not {a})", f"(({a}) is true)", f"(({a}) is not false)", f"({a} {c(['=', '<>', '<', '>=', 'is distinct from'])} {b})",
                  f"coalesce({a}, {b})", f"case when {a} then {b} else (n > 1) end"])
    op = c(["=", "<>", "<", "<=", ">", ">=", "is distinct from", "is not distinct from"])
    return c([
        f"({num(d - 1)} {op} {num(d - 1)})", f"({text(d - 1)} {op} {text(d - 1)})", f"({date(d - 1)} {op} {date(d - 1)})",
        f"({num(d - 1)} in (2, 7, {c(['0', 'null', '2.5'])}))", f"({num(d - 1)} not in (2, 7, 0))",
        f"({text(d - 1)} in ('coal', 'WIND', 'a'))", f"({text(d - 1)} {c(['like', 'ilike', 'not like', 'not ilike'])} '{c(['%a%', 'c%', '%D', '_o%', 'coal', '', '%', 'É%', '%é%'])}')",
        f"({num(d - 1)} between {num(0)} and {num(0)})", f"({c([num, text, date])(d - 1)} is {c(['', 'not '])}null)",
        f"(d > '2020-01-15')", f"(ts <= '2021-06-30 23:59:59')", f"(n > '2')",
    ])


def agg(d):
    f = c(["", "", f" filter (where {boo(d - 1)})"])
    x = c([num, num, text, date])
    return c([
        "count(*)", f"count(*){f}", f"count({x(d)}){f}", f"count(distinct {x(d)}){f}", f"sum({num(d)}){f}", f"avg({num(d)}){f}",
        f"min({x(d)}){f}", f"max({x(d)}){f}", f"median({num(d)}){f}", f"sum(n){f}", f"max(mw){f}", f"count(distinct kind){f}",
    ])


for _ in range(count):
    where = f" where {boo(2)}" if R.random() < 0.6 else ""
    limit = f" limit {R.randint(1, 12)}" + (f" offset {R.randint(0, 20)}" if R.random() < 0.4 else "") if R.random() < 0.4 else ""
    way = lambda: c(["", " desc", " nulls first", " desc nulls first", " asc nulls last"])
    if R.random() < 0.5:
        xs = [c([num, text, date, boo])(2) for _ in range(R.randint(1, 3))]
        order = f" order by {c([lambda _: 'n', lambda _: 'mw', lambda _: 'kind', lambda _: 'd', lambda d: num(d) + ' + n', lambda d: text(d) + ' || kind'])(1)}{way()}, id{c(['', ' desc'])}"
        items = ', '.join(f'{x} as x{i}' for i, x in enumerate(xs))
        if R.random() < 0.2:
            # kept as a table on the way, in whatever type it has
            print(f"with b as (select id, {items} from t{where} order by id limit 30) select *, count(*) as c from b group by all order by id")
            continue
        print(f"select id, {items} from t{where}{order}{limit}")
    else:
        keys = [c([num, text, date, boo])(c([0, 1, 1, 2])) for _ in range(c([0, 1, 1, 1, 2]))]
        aggs = [agg(1) for _ in range(R.randint(1, 3))]
        items = [f"{k} as k{i}" for i, k in enumerate(keys)] + [f"{a} as a{i}" for i, a in enumerate(aggs)]
        having = f" having {c(['count(*) > 2', 'max(n) > 1', 'min(id) < 9 or count(kind) > 3', 'sum(n) is not null'])}" if R.random() < 0.3 else ""
        order = ""
        if keys:
            ks = [f"k{i}{way()}" for i in range(len(keys))]
            order = " order by " + ", ".join(([f"a0{way()}"] if R.random() < 0.5 else []) + ks)
        print(f"select {', '.join(items)} from t{where}{' group by all' if keys else ''}{having}{order}{limit}")
