---
type: BigQuery Table
title: Nightly stock snapshot
description: How many units of each product every warehouse held at midnight.
tags: [inventory, replenishment]
---
# Schema

| Column | Type | Notes |
| --- | --- | --- |
| `wh_id` | STRING | Site code, for example `GNT1`. |
| `sku` | STRING | Joins to the product table. |
| `bin_cd` | STRING | Aisle, rack and shelf in one code. |
| `qty` | INT64 | Can be negative after a late booking. |
| `qty_rsv` | INT64 | Part of `qty` that open orders already claim. |
| `cost_amt` | NUMERIC | Purchase price of one unit, in euro. |
| `cnt_at` | TIMESTAMP | Last time a person counted the shelf. |
| `snap_dt` | DATE | Local date of the site, not UTC. |

The job runs at 00:10 local time for each site. A site that closes late can still
book goods at that time, and those bookings then land in the next date. Sum `qty`
over all shelves before you compare it with the shop site, because the shop site
does not know the shelf.

# Gaps

The site in Ghent moved to new scanners in March 2026. Its rows for 9 to 12 March
are absent, and nobody can rebuild them. Charts that show one line for each site
must not join the dots across those four days.

The site in Lyon opened in June 2024 and reports from its second week. Its first
week exists only on paper.

A product that leaves the range keeps its rows for 90 days with a `qty` of zero. After
90 days the job stops writing them, so a missing row is not the same as an empty
shelf. Join to the product table and read its end date before you draw a conclusion
about an old product.

Goods that travel between two sites belong to neither of them. They leave the first
site when the truck departs, and they join the second site when a person scans the
pallet. On a busy Monday this can hide up to two percent of all goods.
