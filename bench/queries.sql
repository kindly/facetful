# facet_count
select "Status", count(*) as n, sum("Capacity (MW)") as mw from t group by "Status"

# facet_filtered
select "Country/area", count(*) as n from t where "Status" = 'operating' group by "Country/area" order by n desc limit 20

# pivot
select "Status", "Technology", count(*) as n from t group by "Status", "Technology"

# year_hist
select "Start year", count(*) as n from t where "Start year" >= 1990 group by "Start year"

# topk
select "Plant / Project name", "Country/area", "Capacity (MW)" from t order by "Capacity (MW)" desc limit 100

# full_sort
select "Plant / Project name", "Capacity (MW)" from t order by "Capacity (MW)" desc

# like_dict
select count(*) from t where "Owner(s)" like '%green%'

# like_blob
select count(*) from t where "Plant / Project name" like '%green%'

# like_2col_facet
select "Status", count(*) as n from t where "Plant / Project name" like '%green%' or "Owner(s)" like '%green%' group by "Status"

# cast_substr
select count(*) from t where cast(substr("GEM unit/phase ID", 2) as int) % 7 = 0

# projection_floats
select "Latitude", "Longitude", "Capacity (MW)" from t

# projection_text
select "Plant / Project name", "GEM unit/phase ID" from t

# select_star_limit
select * from t limit 100

# in_list_dict
select count(*) from t where "Status" in ('operating', 'construction', 'announced')

# computed_decade
select ("Start year" / 10) * 10 as decade, count(*) as n from t where "Start year" >= 1900 group by ("Start year" / 10) * 10

# computed_bucket_float
select floor("Capacity (MW)" / 100) * 100 as bucket, count(*) as n, sum("Capacity (MW)") as mw from t where "Capacity (MW)" is not null group by floor("Capacity (MW)" / 100) * 100

# topk_tiebreak
select "GEM unit/phase ID", "Plant / Project name", "Capacity (MW)" from t where "Capacity (MW)" is not null order by "Capacity (MW)" desc, "GEM unit/phase ID" asc limit 100

# topk_order_text
select "Plant / Project name", "Country/area", "Capacity (MW)" from t order by "Plant / Project name" asc limit 100

# full_sort_dict
select "Country/area", "Capacity (MW)" from t order by "Country/area" asc

# conditional_kpis
select "Type", sum(case when "Status" = 'operating' then 1 else 0 end) as op_n, sum(case when "Status" = 'operating' then "Capacity (MW)" end) as op_mw from t group by "Type"

# between_int
select "Status", count(*) as n from t where "Start year" between 2000 and 2020 group by "Status"

# in_list_int
select count(*) as n from t where "Start year" in (2018, 2019, 2020, 2021, 2022)

# count_distinct_grouped
select "Status", count(distinct "Country/area") as countries, count(*) as n from t group by "Status"

# high_cardinality_group
select "GEM unit/phase ID", count(*) as n from t group by "GEM unit/phase ID"

# scalar_dict_lower
select count(*) as n from t where lower("Status") = 'operating'
