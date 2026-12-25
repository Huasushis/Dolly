# Reference models

These three files are the executable part of the Dolly Core 07 design. They
favour being easy to check over being fast, and nothing in the product imports
them. The scripts one level up run random inputs through a model and through
the Rust code and require equal results.

| File | Model of | Compared by |
|---|---|---|
| `arbiter.py` | order in which waiting work gets the shared resource | `../check_schedule.py` |
| `graph.py` | which connections are valid, and strict JSON | `../check_graph.py`, `../check_strict_json.py` |
| `ledger.py` | stored state and delivery between modules | `../check_store.py` |

Fix a disagreement by finding out which side contradicts the specification in
`docs/`. Do not edit a model to match the code. The only change made here to
the original files is the import path in `ledger.py`.
