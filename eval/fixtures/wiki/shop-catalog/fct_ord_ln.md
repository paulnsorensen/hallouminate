---
type: BigQuery Table
title: Order line facts
description: One row for each item that a customer bought, with the price after discounts.
tags: [revenue, basket]
---
# Schema

| Column | Type | Notes |
| --- | --- | --- |
| `ord_id` | STRING | Key of the purchase. |
| `sku` | STRING | Joins to the product table. |
| `net_amt` | NUMERIC | Amount in the currency of the store. |
| `sold_at` | TIMESTAMP | Time of payment, in UTC. |

# Partitions

The table has one partition for each day of `sold_at`. A query without a date
filter scans five years of data, so the warehouse rejects it.
