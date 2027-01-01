---
type: BigQuery Table
title: Refund ledger
description: Money that went back to customers, by reason and by payment method.
tags: [chargeback, returns]
---
# Schema

| Column | Type | Notes |
| --- | --- | --- |
| `rfnd_id` | STRING | Key of the row. |
| `ord_id` | STRING | Key of the purchase. |
| `sku` | STRING | Empty when the whole purchase is reversed. |
| `reason_cd` | STRING | `damaged`, `late`, `wrong_size` or `other`. |
| `mthd_cd` | STRING | `card`, `voucher` or `bank`. |
| `amt` | NUMERIC | Always positive, in the currency of the store. |
| `fx_rate` | NUMERIC | Rate to the euro on the day of the payout. |
| `agent_id` | STRING | Empty when the shop site created the row. |
| `opened_at` | TIMESTAMP | Time of the request, in UTC. |
| `paid_at` | TIMESTAMP | Time of the payout. Empty while it is open. |

Each row is final after `paid_at` has a value. A correction adds a second row with
the same `ord_id` and a new `rfnd_id`.

# Known limits

The payment provider settles in batches, and its file arrives at 06:00 the next
morning. The totals of today are therefore one day behind the provider portal. Use
the portal when support needs the state of a single case right now.

Voucher payouts do not pass through the provider. The shop site writes them at once,
so they can show up hours before a card payout of the same purchase. A report that
groups by hour must leave vouchers out, or the morning peak looks too small.

Rows before 2022 have no `agent_id`. The old support tool kept the name of the
employee in a free text note, and the import dropped the note. Do not read an empty
value in those years as a request from the shop site.
