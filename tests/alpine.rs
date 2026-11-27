use bladefmt::{Formatter, format};
use std::fs;

fn stable(source: &str) -> String {
    let output = format(source).unwrap();
    assert_eq!(format(&output).unwrap(), output);
    assert!(!output.contains("bladefmt-alpine-value-"));
    output
}

#[test]
fn formats_escaped_component_class_and_style_as_javascript() {
    let source = r#"<x-button :count="$count+1" ::class="{danger:isDeleting,selected:isSelected}" ::style="{color:'red',display:isVisible?'flex':'none'}" />"#;
    let output = stable(source);
    assert!(output.contains(r#":count="$count + 1""#), "{output}");
    assert!(
        output.contains(r#"::class="{ danger: isDeleting, selected: isSelected }""#),
        "{output}"
    );
    assert!(
        output.contains(r#"::style="{ color: 'red', display: isVisible ? 'flex' : 'none' }""#),
        "{output}"
    );
    assert_eq!(
        output,
        stable(&source.replace("::", "x-bind:")).replace("x-bind:", "::")
    );
}

#[test]
fn escaped_bindings_share_alpine_layout_at_the_same_depth() {
    let code = r#"<x-button ::class="{ 'text-gray-500':!enabled,'bg-red-500':hasFailed,'font-bold':isSelected }" ::style="{color:isSelected?'darkblue':'black',display:visible?'flex':'none'}" />"#;
    let source = format!("<main>\n@if($ready)\n{code}\n@endif\n</main>");
    let equivalent_html = format!(
        "<main><section>{}</section></main>",
        code.replace("::", "x-bind:")
    );
    let project = tempfile::tempdir().unwrap();
    for style in ["space", "tab"] {
        fs::write(
            project.path().join(".editorconfig"),
            format!("root = true\n[*.blade.php]\nmax_line_length = 60\nindent_style = {style}\nindent_size = 2\n"),
        )
        .unwrap();
        let formatter = Formatter::from_path(&project.path().join("view.blade.php"), None).unwrap();
        let output = formatter.format(&source).unwrap();
        let expected = formatter
            .format(&equivalent_html)
            .unwrap()
            .replace("<section>", "@if ($ready)")
            .replace("</section>", "@endif")
            .replace("x-bind:", "::");
        assert_eq!(output, expected);
        assert!(output.contains("::class=\"{\n"), "{output}");
        assert!(output.contains("::style=\"{\n"), "{output}");
        assert_eq!(formatter.format(&output).unwrap(), output);
    }
}

#[test]
fn event_statements_share_html_handler_layout() {
    let source = r#"<main><section><button x-on:click.prevent="count++;if(count>10){reset();close()}" @keyup.enter="open=!open">Go</button></section></main>"#;
    let output = stable(source);
    let html = stable(
        &source
            .replace("x-on:click.prevent", "onclick")
            .replace("@keyup.enter", "onkeyup"),
    );
    assert_eq!(
        output
            .replace("x-on:click.prevent", "onclick")
            .replace("@keyup.enter", "onkeyup"),
        html
    );
    assert!(output.contains("count > 10"), "{output}");
}

#[test]
fn alpine_layout_in_blade_matches_html_at_the_same_depth() {
    let code = r#"<div x-bind:class="{ 'text-gray-500': !enabled, 'bg-red-500': hasFailed, 'font-bold': isSelected }" x-init="start();setup()" x-modelable="state[ index ]" x-intersect:enter.once="load();track()"></div>"#;
    let blade = stable(&format!("<main>\n@if($ready)\n{code}\n@endif\n</main>"));
    let html = stable(&format!("<main><section>{code}</section></main>"));
    assert_eq!(
        blade
            .replace("@if ($ready)", "<section>")
            .replace("@endif", "</section>"),
        html
    );
}
