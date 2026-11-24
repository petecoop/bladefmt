# bladefmt

bladefmt is a standalone Rust formatter for Laravel Blade. For plain markup and embedded code, aim for the same output as Oxfmt given the same settings and nesting depth. Build on Oxc’s Cargo crates in-process. Keep the CLI independent of the Oxfmt executable and Node.js.

## Architecture

- Use Oxc’s Vue implementation as the closest reference for a Blade dialect. Start with `crates/oxc_formatter_htmlish/src/print/vue.rs` and `js_root_of` in `apps/oxfmt/src/core/embed/dispatcher.rs` at the pinned Oxc revision. Vue passes typed context for expressions and event handlers. bladefmt already dispatches embedded code through a shared `FormatSession`, so child layout participates in the surrounding HTML layout.
- The HTML formatter is an internal Oxc crate. Upgrade the Oxc crates together and keep the `oxc_allocator` patch aligned with them. Oxc’s external parsers and its printers must share the same allocator crate instance.
- `ConditionalProjection` uses temporary HTML wrappers for standalone conditional directives. This is a prototype. For broader support, model Blade syntax in the template tree. Branches can cross HTML tag boundaries, and Blade can appear inside attributes and scripts. Preserve the original source when the formatter cannot safely identify those boundaries.

Add regressions for new Blade syntax that check idempotence and preservation of ambiguous input. For shared layout rules, compare against equivalent HTML at the same depth.

## Verification

Run `cargo test` from the repository root to verify changes.
