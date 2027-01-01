---
type: Metric
title: Weekly active buyers
description: Counts the people who paid for at least one order in the last seven days.
tags: [kpi, retention]
---
# Definition

```sql
SELECT
  st.country_cd,
  st.region_nm,
  COUNT(DISTINCT ln.cust_id) AS wab,
  COUNT(DISTINCT ln.cust_id) / MAX(st.open_days) AS wab_per_open_day
FROM fct_ord_ln AS ln
JOIN dim_store AS st
  ON st.store_id = ln.store_id
WHERE ln.sold_at >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 7 DAY)
  AND ln.net_amt > 0
  AND st.is_test = FALSE
GROUP BY st.country_cd, st.region_nm
```

The number moves each hour, because the window ends now and not at midnight. Use the
Monday 08:00 value in a slide, so that two slides of one week agree. The country sum
is larger than the total, because one person can shop in two countries.

# Caveats

A guest checkout has no account, so the metric leaves it out. In December about a
third of all purchases are guest checkouts, and the metric then falls while sales
rise. Show the guest share next to it in that month.

A family that shares one login counts once. A person with two logins counts twice. The
team measured both effects in 2025, and they cancel each other out to within one
percent.

Gift cards count on the day somebody buys the card, not on the day somebody spends it.
This makes the first week of January look quiet, although the stores are full.

The figures before May 2023 come from the old till system and miss two stores. Nobody
plans to load them again, because the till vendor deleted the source files. Start each
long chart in June 2023, and say so in the footnote of the slide.

Staff purchases count too. They are less than one percent of the total in a normal
month, but the staff sale in October doubles them for two days.
