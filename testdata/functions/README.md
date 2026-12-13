# Function List fixtures

Open any sample in ZPad, open the sidebar, and switch to **Funcs** (or run
**View: Toggle Function List**). Clicking a row jumps to the symbol.

| File | Expected symbols |
| --- | --- |
| `sample.c` | `Point`, `Color`, `add`, `reset`, `main` |
| `sample.cpp` | `Point`, `Greeter`, `greet`, `add` |
| `sample.go` | `Area`, `add`, `main` |
| `sample.rs` | `Point`, `Shape`, `area`, `add`, `main` |
| `sample.py` | `Shape`, `Rectangle`, `__init__`, `area`, `VERSION`, `add`, `main` |
| `Sample.java` | `Shape`, `Point`, `area`, `main`, `Greeter`, `greet` |
| `sample.php` | `Demo`, `Shape`, `Point`, `__construct`, `area`, `make`, `add` |
| `sample.sh` | `greet`, `add`, `main` |

`cargo test -p zpad-app --bin zpad function_list_extracts_common_language_symbols`
checks all eight files against their tree-sitter `tags.scm` queries.
