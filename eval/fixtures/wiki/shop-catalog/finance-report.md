# Monthly finance report

The report joins order line facts to the refund ledger. It lists order line facts
by store, then subtracts the refund ledger for the same month. Weekly active buyers
appear on the cover page, next to weekly active buyers of the year before.

## Inputs

The nightly stock snapshot gives the value of goods on hand. The customer dimension
gives the segment of each buyer. When a stalled carrier import delays the delivery
dates, the team must recover the carrier import before it closes the month.
