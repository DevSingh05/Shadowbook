# Order-level captures

`convert_open_book.py` turns one hour of the public dataset *An Open Book* into an `l4Book`
capture, the frames a Hyperliquid node's `order_book_server` sends. `shadowbook serve --replay`
and `sb-calibrate evaluate-l4` read it, plain or gzipped.

The dataset: Albers, Cucuringu, Howison, Shestopaloff, *An Open Book*, Zenodo,
[doi:10.5281/zenodo.18184441](https://doi.org/10.5281/zenodo.18184441), licensed
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). Captures made from it, including
`fixtures/l4/BTC.l4.jsonl.gz`, are derived from it under that license: the diffs and statuses
were joined on order id, timed, and reshaped into `l4Book` frames.

Download commands and the measurement are in [docs/accuracy.md](../../docs/accuracy.md#order-level-data).
