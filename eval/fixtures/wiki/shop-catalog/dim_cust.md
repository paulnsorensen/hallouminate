---
type: BigQuery Table
title: Customer dimension
description: The current address, segment and consent choice of each account holder.
tags: [pii, gdpr, crm]
---
# Schema

| Column | Type | Notes |
| --- | --- | --- |
| `cust_id` | STRING | Stable key. Never reused. |
| `seg_cd` | STRING | Set each night by the scoring job. |
| `mkt_ok` | BOOL | False until the person opts in. |

# Access

Only the `retention-analyst` group can read the raw columns. Other groups get a
view that hashes the key and drops the street name.
