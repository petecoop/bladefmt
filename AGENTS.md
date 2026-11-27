# bladefmt

bladefmt is a standalone Rust formatter for Laravel Blade. For plain markup and embedded code, aim for the same output as Oxfmt given the same settings and nesting depth. Run the Oxc, Mago, and RustyWind libraries in-process so the CLI and Rust library need no external formatter executables or Node.js.

## Architecture

- The Blade parser builds a source-backed AST. `ParsedTemplate` owns the directive tree, source boundaries, and typed inline fragments such as echoes, comments, and PHP blocks. Each directive branch owns its body, including nested blocks and mixed-language chunks. Extend the AST for new Blade syntax and leave HTML and embedded language parsing to their respective parsers. [`src/ast/`](src/ast/)
- `TemplateProjection` lowers the AST to temporary markup, validates where Blade fragments land, and restores them after Oxc formats the markup. The layout bridge inserts supported inline Blade nodes into Oxc's document before printing so their rendered width affects line breaks. Plain HTML goes directly through the shared engine. [`src/format.rs`](src/format.rs) · [`src/format/layout.rs`](src/format/layout.rs)
- The engine resolves project settings and dispatches embedded JavaScript, TypeScript, CSS, JSON, GraphQL, and HTML through Oxc's shared `FormatSession`. Alpine uses the same session to put expressions, event handlers, and supported `x-for` headers into the HTML layout document. For typed JavaScript contexts, refer to Oxc's `crates/oxc_formatter_htmlish/src/print/vue.rs` and `js_root_of` in `apps/oxfmt/src/core/embed/dispatcher.rs` at the pinned revision. [`src/engine.rs`](src/engine.rs) · [`src/ast/attributes.rs`](src/ast/attributes.rs) · [`src/alpine.rs`](src/alpine.rs)
- Mago's lexer locates PHP boundaries, and its formatter handles supported echoes, directive arguments, component bindings, and PHP blocks. The engine loads PHP style from `mago.toml` and gives all embedded code the template layout resolved from `.editorconfig`. [`src/php.rs`](src/php.rs) · [`src/editorconfig.rs`](src/editorconfig.rs)
- Tailwind class sorting uses `rustywind_core` and reads static JavaScript config objects through Oxc's parser. Keep Blade expressions and conditional groups intact when sorting classes. [`src/tailwind.rs`](src/tailwind.rs)
- Branches can cross HTML tag boundaries, and Blade can appear inside attributes and scripts. Use the HTML, JavaScript, and CSS parsers to validate supported contexts. Reversible fallback projections handle specific boundary cases. If the formatter cannot safely restore the original syntax, preserve the source and report a `SkipReason` with an original source line when available. [`src/format/embedded.rs`](src/format/embedded.rs) · [`src/format/fallback.rs`](src/format/fallback.rs)
- The HTML formatter is an internal Oxc crate. Upgrade the Oxc crates together and keep the `oxc_allocator` patch and the explicit `oxc-htmlish-parser` and `oxc-css-parser` versions aligned with the pinned revision. Oxc's external parsers and printers must share the same allocator crate instance. Keep the Mago crates on the same release.

Add regressions for new Blade syntax that check idempotence and preservation of ambiguous input. For shared layout rules, compare against equivalent HTML at the same depth.

## Code style

Minimise code comments. Make the code explain itself with descriptive function, variable, and type names, and pull an unclear expression into a well-named helper or local instead of annotating it. If a comment is a useful explanation keep it short maximum 2 lines.

## Verification

Run `cargo test` from the repository root to verify changes.

Prefer adding formatter regressions to the `blade_formatter` fixture suite with `.input.blade` and `.expected.blade` files where possible. Use per-fixture `.mago.toml` files when PHP settings are needed; the suite checks expected output and idempotence.
