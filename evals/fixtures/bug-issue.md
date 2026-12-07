Running `order-report` on an orders file that has no orders yet (only the `#` header line) fails instead of printing an empty report:

```
$ printf '# id|customer|currency|SKU:quantity:unit_price_cents,...\n' > empty.txt
$ order-report empty.txt
order-report: page 1 does not exist (1..=0)
usage: order-report [--page N] [--per-page N] [ORDERS_FILE]
```

It exits with status 2, so the nightly job that runs the report on each day's orders file marks every day without orders as a failure.

Expected: page 1 of an empty orders file prints the header `Orders, page 1 of 1` with no rows and exits 0.
