# log-level-dynamic-filter-utils

Compiles a directive string into a tree that resolves the effective log level for a module at runtime.

```rust
use log_level_dynamic_filter_utils::{DirectiveTree, Level};

let tree = DirectiveTree::compile("info,net.http=debug,noisy=off").unwrap();

assert_eq!(tree.effective_level("net.http.client"), Level::Debug);
assert_eq!(tree.effective_level("net"), Level::Info);
assert!(tree.enabled("net.http", Level::Debug));
assert!(!tree.enabled("noisy", Level::Error));
```

## Why this exists

Logging filters are usually checked on the hot path of every log statement, but the filter description is fixed at startup. Parsing the directive string on each check would mean allocating and splitting strings millions of times. This library separates the two: `compile` parses once into a `DirectiveTree`, and `effective_level` and `enabled` walk that tree without allocating. The trade-off is that changing the filter means recompiling and swapping the tree; there is no mutation API. That is fine for the intended use, where the directive comes from configuration or an environment variable read at startup.

## Syntax and the one decision that matters

A directive string is a comma-separated list of clauses:

- `off`, `error`, `warn`, `info`, `debug`, `trace` set the global default.
- `module=level` sets the level for `module` and everything beneath it.

When several clauses match, the longest matching module path wins, so `net.http=debug` beats `net=warn` for `net.http.client`. If nothing matches, the global default applies, falling back to `error` when no default was given.

A bare level token is always read as the global default, never as a module named after a level. That means there is no way to write an override for a module literally called `debug`; you would have to rename the module. I chose this because the alternative makes `info` ambiguous to every reader, and an unambiguous grammar is worth more than a rare edge case.

## The awkward edge

Prefix matching is by path segment, not by string. A clause for `net` applies to `net` and `net.http`, but not to `network`. If you have modules whose names share a prefix without a dot between them, you must spell out each one. Empty clauses from trailing commas are skipped, but an empty module name (`=debug`) or an empty segment (`a..b=debug`) is a `ParseError`.
