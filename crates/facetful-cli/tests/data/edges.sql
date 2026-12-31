select 0/0, -1/0, 1%0, 1//0, 7.5//2, -7//2, -7%3, 7//2.0
select 2.5::int, 3.5::int, 2.5::double::int, 3.5::double::int, -2.5::double::int, '2.5'::int, '2.7'::int, '-2.5'::int
select substr('Alpha',-3), substr('Alpha',0), substr('Alpha',0,3), substr('Alpha',-3,2), substr('Alpha',-9), substr('Alpha',-9,6), substr('Alpha',3,-2), substr('Alpha',9), substr('Alpha',-3,-1), substr('Alpha',0,-1), substr('Alpha',1,-1),substr('Alpha',2,0)
select strftime('%Y', DATE '2020-01-01'), strftime(DATE '2020-01-01','%Y')
select typeof(DATE '2020-01-01'+1), typeof(DATE '2020-01-01'-DATE '2019-01-01'), DATE '2020-01-01'+1, DATE '2020-01-01'-DATE '2019-01-01'
select (TIMESTAMP '2020-01-15 10:00:00.120')::text, (TIMESTAMP '2020-01-15 10:00:00')::text, (DATE '2020-01-15')::text, true::text, 'a'||true, concat('a',true,DATE '2020-01-15'), 'a'||DATE '2020-01-15', 1||'a', concat(null), typeof(concat(null))
select trim('  a	 '), ltrim('xxa','x'), replace('abc','','z'), instr('abc','z'), instr('abc','')
select pow(-1,0.5), pow(0,-1)
select round(2.5::double), round(-2.5::double), round(1234.567::double,1), round(1250::double,-2), round(15,-1)
select greatest(1,2.5), least(3,null), greatest('a','b'), greatest(null,null), coalesce(null,1,2.5)
select 'a' glob '[!b]', 'a' glob '[^b]', '^' glob '[^b]', 'b' glob '[^b]'
select count(*) from t where kind like 'coal'
select rowid from t limit 2
select 1,2,
select id, n, from t limit 1
select id from t where id in (1,2,)
select kind, count(*), from t group by kind, order by 1 limit 1
from t limit 1
from t select id limit 1
select id+1 as y, y*2 as z from t limit 1
select kind, count(*) as n from t group by all having n > 1
select kind, count(*) as c from t group by all having c > 1
select kind, count(*) c from t group by all order by all
select kind, count(*) c from t group by all order by all desc
select KIND, "KIND" from t limit 1
select KIND as k from t group by K order by k desc
select id from t where mw > '50' order by 1
select string_agg(name) from t
select group_concat(name,'|') from t
select kind, sum(mw) filter (where id>2) s from t group by kind order by kind
select case kind when 'coal' then 1 else 0 end c from t order by id
select * exclude d from t limit 1
select try_cast('abc' as int), try_cast('12' as int)
select 'Ünder' ilike 'ünd%', 'a_b' like 'a!_b' escape '!'
select round(n) r, abs(n), floor(mw), floor(n), ceil(mw) from t where id=5
select count(*) from t where id = 1.5
select /* hi */ 1 == 1
select id from t limit 2 offset 1
select id from t offset 4
select 9007199254740993
select nullif(1,2.5), ifnull(n,2.5) from t limit 1
select date_part('dow', d), 5 between 1 and 10 from t limit 1
select id from t where kind is distinct from 'coal' order by id
select max(id) from t where false
select 1 where false
select count(*) from t having count(*) > 100
select upper('straße'), lower('İ'), length('é')
select n as mw, mw*2 as z from t limit 1
select count(*) as c, c*2 as z from t
select min(mw) as mw from t having mw >= 0
select 5 is distinct from null, null is not distinct from null
select 'a' in ('b',null)
select date_trunc('hour', DATE '2020-01-15'), date_trunc('month', TIMESTAMP '2020-01-15 10:00:00')
select upper('ŉ ǰ ﬁ ᾳ'), lower('ΑΣ')
select 3 % -2, -3 % 2, 5.5 % 2
select round(-1.25::double,1), round(2.675::double,2), round(1e300::double,2), round(0.285::double,2)
select name from t order by name
select count(distinct kind), count(kind), count(name) from t
select id from t where not (mw > 60) order by id
select '2020-01-15'::date = DATE '2020-01-15', '2020-01-15 10:00:00'::timestamp::date
select 7 // 2 // 2, 7 / 2 / 2, 2 * 7 // 3
select stddev(mw) from t where id=1
select id from t where name between 'A' and 'H' order by id
select mod(5,3), 'x' || 2
select id, name, kind, mw, n, d, ts from t order by id
select id, mw from t order by mw, id
select id, mw from t order by mw desc, id
select id, n from t order by n desc, id limit 5
select id, n from t order by n, id limit 50 offset 45
select id, n from t order by n nulls first, id limit 5
select id, kind from t order by kind, id
select id, kind from t order by kind desc, id limit 5
select id, kind from t order by kind desc nulls first, id limit 9
select id, name from t order by name desc, id limit 5
select id, d from t order by d desc, id limit 5
select id from t order by n * 2 desc, id limit 12
select id from t order by n * 2, id
select kind, count(*) as c from t group by kind order by kind
select kind, count(*) as c from t group by kind order by kind desc
select kind, count(*) as c from t group by kind order by kind desc limit 3
select n, sum(mw) as s from t group by n order by s desc, n
select n, sum(mw) as s from t group by n order by s limit 4
select n, kind, count(*) from t group by n, kind order by n desc, kind limit 10
select kind, count(*) as c from t group by kind having count(*) > 8 order by kind
select kind, count(*) as c from t group by kind having c > 8 and max(mw) > 100 order by c desc, kind
select kind, avg(mw) as a from t where n > 0 group by kind having count(distinct n) > 1 order by kind limit 2 offset 1
select kind, count(*) as c from t group by kind having kind is not null order by c, kind
select kind from t group by kind having min(id) < 4 order by kind
select n, count(*) from t group by n having count(*) > 100
select count(*) from t having count(*) > 10
select sum(n) from t where id < 0 having count(*) = 0
select kind, count(*) as c from t group by kind having not (c > 8) order by all
select lower(kind) as k, count(*) from t group by k having k <> 'wind' order by k
select kind, n, count(*) as c, from t group by all having c > 1 order by all
select kind, n, count(*) as c from t group by all order by all desc limit 7
from t where n > 2 order by id
from t select kind, count(*) group by kind order by kind
from (from t select id, n where n > 2) select sum(n)
with a as (from t where n > 0) from a select count(*)
select * exclude (name, kind,) from t order by id limit 3
select * exclude (d), id as again from t order by id limit 2
select id from t where name like 'alpha%' order by id
select id from t where name ilike 'alpha%' order by id
select id from t where name like '%a%' order by id
select id from t where name ilike '%É%' order by id
select id from t where name like '%é%' order by id
select id from t where name not ilike '%A%' order by id
select id from t where name like '100\%' escape '\' order by id
select id from t where name like 'a!_b' escape '!' order by id
select id from t where name like 'a_b' order by id
select id from t where name ilike '_LPHA' order by id
select id from t where kind like 'coal' order by id
select id from t where kind ilike 'coal' order by id
select id from t where kind not like 'c%' order by id
select id from t where kind like '%d' or kind ilike 'éol%' order by id
select id from t where name like '' order by id
select id from t where name like kind || '%' order by id
select id from t where name glob 'a*' order by id
select id from t where name glob '[!a-z]*' order by id
select id from t where name glob '*?*[%]' order by id
select id, n / 2, n // 2, n % 2, n / 0, n // 0, n % 0 from t order by id
select id, mw / 2, mw // 2, mw % 2, mw / 0, mw // 0, mw % 0 from t order by id
select id, mw / n, mw // n, n / mw, mw % n from t order by id
select id, -n, -mw, abs(n), abs(mw) from t order by id
select id, n + mw, n * 1.5, n - 0.5 from t order by id
select n / 4 as q, count(*) from t group by q order by q
select n // 4 as q, count(*) from t group by q order by q
select id, mw::int, mw::bigint, n::double, n::text, mw::text, d::text, ts::text from t where mw is null or mw < 1e9 order by id
select mw::text as s, count(*) from t group by s order by s
select n::text || ':' || mw::text as s from t order by id
select id, substr(name, 2), substr(name, -2), substr(name, 0, 2), substr(name, 2, 2), substr(name, -3, 2), substr(name, 3, -2) from t order by id
select id, substr(name, n) from t order by id
select id, substr(name, n, 2), substr(name, 1, n) from t order by id
select substr(kind, 0, 3) as k, count(*) from t group by k order by k
select substr(kind, -2) as k, count(*) from t group by k order by k
select substr(d::text, 1, 4) as y, count(*) from t group by y order by y
select id, upper(name), lower(name), length(name) from t order by id
select upper(kind) as k, count(*) from t group by k order by k
select id, trim(name), ltrim(name), rtrim(name), replace(name, 'a', 'bb'), instr(name, 'a') from t order by id
select id, concat(kind, '-', n), kind || '-' || n, concat(d, ts, mw) from t order by id
select id, concat(kind, null, 'x') from t order by id
select concat(kind, '!') as k, count(*) from t group by k order by k
select kind || '!' as k, count(*) from t group by k order by k
select id, greatest(n, 2), least(n, 2), greatest(mw, n), least(kind, name), greatest(kind, 'm') from t order by id
select id, coalesce(n, mw), coalesce(mw, n, 0), ifnull(kind, 'none'), nullif(n, 2) from t order by id
select id, case when n > 2 then n else mw end, case when n > 2 then n end, if(n > 2, 'a', 'b') from t order by id
select case n when 2 then 'two' when 7 then 'seven' else 'other' end as k, count(*) from t group by k order by k
select id, d + 1, d - 1, d - DATE '2020-01-01', year(d), month(d), day(d), quarter(d), dayofweek(d) from t order by id
select id, date_trunc('month', d), date_trunc('week', d), date_trunc('quarter', ts), date_trunc('hour', ts), date_trunc('day', ts) from t order by id
select date_trunc('year', d) as y, count(*) from t group by y order by y
select id, hour(ts), minute(ts), second(ts), ts::date, d::timestamp, extract(year from ts), date_part('month', d) from t order by id
select id, strftime(d, '%Y-%m'), strftime(ts, '%H:%M:%S'), strftime('%d/%m/%y', d), strftime(d, '%b %B %j') from t order by id
select id from t where d = '2020-01-15' order by id
select id from t where d > '2020-01-15' order by id
select id from t where d between '2020-01-01' and '2021-01-01' order by id
select id from t where d in ('2020-01-15', '2000-02-29') order by id
select id from t where d in (DATE '2020-01-15') order by id
select id from t where ts > '2020-01-15 10:00:00' order by id
select id from t where ts > d order by id
select id from t where ts >= '2020-01-15' order by id
select id from t where year(d) = 2020 order by id
select id from t where d::text like '2020%' order by id
select id from t where n is distinct from 2 order by id
select id from t where n is not distinct from null order by id
select id from t where kind is distinct from name order by id
select id from t where (n > 2) is true order by id
select id from t where (n > 2) is not true order by id
select id from t where (n > 2) is false order by id
select id from t where (n > 2) is not false order by id
select id, n > 2, n is null, not (n > 2), true, false from t order by id
select id from t where true and n > 2 order by id
select id from t where false or n > 2 order by id
select id from t where n > '2' order by id
select id from t where n = '7' order by id
select id from t where n in ('7', 2) order by id
select id from t where mw > '50' order by id
select id from t where n = 2.5 order by id
select id from t where n < 2.5 order by id
select id from t where n between 1.5 and 7.5 order by id
select id from t where mw in (2.5, 75) order by id
select id from t where mw = 0 order by id
select id from t where mw = -0.0 order by id
select id from t where n not in (2, 7) order by id
select id from t where n not in (2, null) order by id
select id from t where kind in ('coal', null) order by id
select rowid, id from t where rowid < 3 order by rowid
select rowid, id from t where rowid = 10
select typeof(d), typeof(ts), typeof(n + 1), typeof(n / 2), typeof(mw), typeof(kind), typeof(n > 2), typeof(d + 1), typeof(d - d), typeof(date_trunc('year', d)) from t limit 1
select count(*), count(n), count(mw), sum(n), sum(mw), avg(n), min(n), max(n), min(mw), max(mw) from t where mw < 1e9
select min(kind), max(kind), min(d), max(d), min(ts), max(ts), min(name), max(name) from t
select kind, median(n), stddev(n) from t group by kind order by kind
select kind, count(*) filter (where n > 2), sum(mw) filter (where n > 2), count(n) filter (where id < 30), min(d) filter (where n < 0) from t group by kind order by kind
select count(distinct n) filter (where id > 10), count(distinct kind), count(distinct d) from t
select kind, string_agg(name, ',') from t group by kind order by kind
select kind, string_agg(n), string_agg(mw, ';'), string_agg(d, ' ') from t group by kind order by kind
select group_concat(kind) from t
select string_agg(kind, '-') filter (where n > 2) from t
select round(mw), round(mw, 1), round(mw, -1), round(n), round(n, -1), floor(mw), ceil(mw) from t where mw is null or mw < 1e9 order by id
select sqrt(abs(mw)), exp(n / 10), ln(abs(mw) + 1), pow(n, 2), sign(mw), sign(n), pi() from t where mw < 1e9 order by id
select sqrt(n) from t where n >= 0 order by id
select sum(sqrt(n)) from t where n > 0
select try_cast(name as int), try_cast(name as date), try_cast(mw as int) from t order by id
select cast(n as text)::int from t order by id
select d::text::date, ts::text::timestamp, ts::text::date from t order by id
select date(d::text), date(ts) from t order by id
select n::smallint from t order by id
select count(*), 1 as one from t
select 1 + 1, 'a', null, 1.5, true, 7 / 2, 7 // 2
select id from t where starts_with(name, 'a') order by id
select id from t where contains(name, 'a') order by id
select n, count(*) from t group by 1 order by 2 desc, 1
select kind, n from t group by 1, 2 order by 1, 2
select n * 2 as id, id from t order by id limit 3
select n as x, x + 1 as y, y * 2 as z from t order by id
select n + 1 as n from t where n = 2
select id from t limit 0
select id from t order by id limit 3 offset 100
select id from t order by id offset 57
select 'it''s', "id" from t order by id limit 1
select id from t order by id limit 1 -- trailing
select 1_000, .5, 1., 1e2
select n between 1 and 7 and kind is not null from t order by id
select not n > 2 from t order by id
select - 2 * 3, 2 - -3, 10 - 4 - 3, 2 + 3 * 4 % 5, 7 % 4 * 2
select 'a' < 'B', 'a' || 'b' = 'ab', 'É' > 'Z'
select id from t where kind = 'coal' or kind = 'wind' and n > 2 order by id
select id from t where not kind = 'coal' and not n > 2 order by id
select coalesce(null, null), nullif(null, 1), greatest(null), least(null, 1)
select max(n + mw), min(n * -1), sum(n) / count(*), sum(n) // 3 from t where mw < 1e9
select sum(n) * 2 as s, avg(mw) > 3 from t where mw < 1e9
select nullif('a', 'a') is null, 1 in (1), 1 in (2, null)
select id from t where id in (select n from t) order by id
select id from t where id not in (select n from t) order by id
select id from t where id not in (select n from t where n is not null) order by id
select id from t where exists (select 1 from t b where b.n = t.id) order by id
select count(*) from (select distinct kind, n from t)
select distinct kind from t order by kind
select distinct kind from t order by kind desc nulls first
select distinct n > 2 from t order by 1
select kind, count(distinct n) from t group by kind order by 2 desc, 1
select 0.1 + 0.2, 1.0 / 3, 3.0 * 2
select 0.1::double + 0.2::double = 0.3::double
select 10 / 4 * 2, 10 // 4 * 2, 10.0 // 4
select id /* a /* b */ c */ from t limit 1
select try_cast('2004/02/29' as date), try_cast('2004-2-9' as date), date '2020/1/5'
select round(42.5, -1000), round(mw, -400) from t limit 1
select id from t order by id offset 42949672960
select kind from t where kind in (select kind from t) order by all
select n, n % 3 as n from t where n is not null order by n, id
select kind, sum(mw) as s from t group by kind order by -s, kind
select kind, sum(mw) as s, count(*) as c from t group by all order by coalesce(s, 0) + c desc, kind
select kind, sum(mw) filter (where id > 3) as s from t group by all order by coalesce(s, 0) desc, kind
select id, mw as m, m * 2 as dbl from t order by coalesce(dbl, 0) + 1 desc, id
select id, -mw as mw from t order by coalesce(mw, 0) + 0, id
select -id as id from t order by id + 0
select -id as id from t order by id
select id as k, count(*) as id from t group by k order by k + 0
select kind as k, count(*) as c from t group by k order by lower(k) nulls last, c
select kind, max(mw) as s from t group by kind order by coalesce(sum(mw), 0) + coalesce(s, 0), kind
select id as x, mw as x from t order by x + 0, id
select id as x, mw as x from t where x < 5 order by id
select id as x, mw as x, x + 100 as y from t order by id
select id as x, count(*) as x from t group by id having x > 1
select kind as k, count(*) as c from t group by k order by case when c > 1 then 0 else 1 end, k
select any_value(kind) from t where kind = 'wind'
select any_value(name), any_value(kind), any_value(mw), any_value(n), any_value(d), any_value(ts), any_value(n > 2) from t
select kind, any_value(name), any_value(kind), any_value(mw), any_value(n), any_value(d), any_value(ts), any_value(n > 2) from t group by kind order by kind
select n, any_value(name), any_value(mw) from t group by n order by n
select kind, any_value(name) filter (where n > 2) as x, any_value(name || '!') from t where id > 5 group by all having any_value(id) > 6 order by any_value(id)
select any_value(n), any_value(name) from t where id < 0
select any_value(5), any_value('x'), any_value(null), any_value(1.5) from t
select any_value(n * 9007199254740991) from t
select any_value(9007199254740993 + id) from t where id = 1
select kind, any_value(x) from (select kind, name as x from t order by id desc) group by kind order by kind
select round(any_value(mw), 1), upper(any_value(name)), any_value(n) + 1 from t where mw < 1e9
-- refused
select typeof(any_value(n)), typeof(any_value(mw)), typeof(any_value(d)), typeof(any_value(n > 1)) from t
select a.kind, any_value(b.name), any_value(a.name) from t a join t b on a.id = b.id group by a.kind order by a.kind
select any_value(distinct kind) from t
select kind, any_value(name order by id desc) from t group by kind order by kind
select substr(name, 40, -39) from t
select 'NaN'::double > 5, 'NaN'::double = 'NaN'::double, -0.0::double = 0.0
select 1e15::double::text, 1e16::double::text, 123456789012345678::double::text, 1e-4::double::text, 1e-5::double::text, 1.5e-7::double::text, (1/3)::text, 1e300::double::text, (1/0)::text, (0/0)::text, (-0.0::double)::text, 1e17::double::text
select date_trunc('year', DATE '2020-05-03'), typeof(date_trunc('year', DATE '2020-05-03')), typeof(date_trunc('day', TIMESTAMP '2020-05-03 01:02:03')), date_trunc('week', DATE '2020-05-03'), date_trunc('quarter', DATE '2020-05-03'), date_trunc('decade', DATE '2025-05-03')
select coalesce(1,'a')
select case when true then 1 else 'a' end
select case when true then 1 else 'b' end
select id from t where d > '2020-01-15 10:00' order by 1
select id from t where n > '2.7' order by 1
select avg(d) from t
select median(d) from t
select * replace (n+1 as n) from t limit 1
select columns('n.*') from t limit 1
select extract(year from d), date_part('month',d), quarter(d), dayofweek(d), week(d), hour(d) from t limit 1
select [1]
select distinct kind, count(*) from t group by kind
select distinct on (kind) kind from t
select cast('true' as boolean), cast(1 as boolean), cast(2.6 as bigint)
select sum(9223372036854775807::bigint + 0) + sum(1) from t
select 1e3, typeof(1e3), 1e3::text, 100::double::text, 0.1::double::text, 123456.789::double::text
select * from t order by all limit 3
select t.* from t order by id limit 2
select id, substring(name, 1, 3), left(name, 2), right(name, 2) from t order by id
select id, left(name, -1), right(name, -2), left(name, 0) from t order by id
select median(n), stddev(n), variance(n), median(mw), stddev(mw) from t where mw < 1e9
select 9223372036854775807 from t limit 1
select sum(id * 9007199254740991) from t
select n from t union all select id from t
select row_number() over (order by id) from t
select id, sum(n) over () from t
select distinct on (kind) kind, id from t order by kind, id
select list(n) from t
select unnest([1,2,3])
select n from t where n > (select avg(n) from t) order by id
select n, (select max(n) from t) from t order by id limit 3
pivot t on kind using count(*)
select id from t where regexp_matches(name, '^[Aa]') order by id
select quantile_cont(mw, 0.5) from t
select arg_max(name, n) from t
select count(*) from t a join t b on a.n = b.n
select count(*) from t a join t b on a.n = b.id
select a.id, b.id as other from t a left join t b on a.n = b.id order by a.id
select a.id from t a cross join (select 1 as one) b order by a.id limit 3
select a.id from t a, t b where a.id = b.id order by a.id limit 3
select a.id from t a full join t b on a.id = b.n order by a.id limit 3
select a.id from t a right join t b on a.id = b.n order by a.id limit 3
select count(*) from t a semi join t b on a.id = b.n
select count(*) from t a anti join t b on a.id = b.n
select count(*) from t tablesample 10%
select n, count(*) from t group by rollup(n)
select date_diff('day', d, DATE '2024-01-01') from t order by id
select d + interval 1 day from t
select current_date from t
select x'41'
select 5 & 3, 5 | 3, 1 << 3, ~1
select 2 ** 3, 2 ^ 3
select name[1:2] from t
select {'a': 1}
select kind collate nocase from t
select kind, sum(n) / sum(sum(n)) over () from t group by kind
select reverse(name), repeat('a', 3), lpad('a', 3, 'x') from t limit 2
select printf('%d', 3), format('{}', 3)
select split_part(name, ' ', 2) from t order by id
select id from t where n = any(select 2) order by id
select 'x' || 1.50
select try_cast('2001-02-29' as date)
select (n * 0.1)::varchar from t
select try_cast('infinity' as date)
select '1_000'::int
select kind, n from t group by *
select typeof(1::tinyint + 1)
select timestamp '2020-01-01 00:00:00.123456'
-- refused, and wrong in DuckDB too
select any_value(min(n)) from t
select kind, sum(mw) as s from t group by kind order by sum(s)
select sqrt(-1)
select ln(0)
select ln(-1)
select cast(300 as tinyint)
select cast(3000000000 as integer)
select date('abc')
select cast('  12 ' as int), cast('1e3' as int), cast(' 1.5' as double), cast('' as int)
select kind, count(*) from t group by kind order by mw
select sqrt(n) from t order by id
select ln(mw) from t order by id
select date(name) from t
select cast(name as int) from t
select n::tinyint from t
select mw::int from t
-- wrong
select kind, mw from t group by kind
select kind as n, count(*) from t group by n order by 1, 2
