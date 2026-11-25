use bladefmt::{Formatter, format};
use std::fs;

fn stable(source: &str) -> String {
    let output = format(source).unwrap();
    assert_eq!(format(&output).unwrap(), output);
    assert!(!output.contains("bladefmt-alpine-value-"));
    output
}

#[test]
fn formats_alpine_bindings_and_expressions_with_oxc() {
    let output = stable(
        r#"<div x-data="{open:false,count:0}" x-bind:class="imageLoaded?'blur-none':'blur-3xl'" :disabled="!open&&count>0" x-show="count>1" x-text="count+1"></div>"#,
    );
    for value in [
        r#"x-data="{ open: false, count: 0 }""#,
        r#"x-bind:class="imageLoaded ? 'blur-none' : 'blur-3xl'""#,
        r#":disabled="!open && count > 0""#,
        r#"x-show="count > 1""#,
        r#"x-text="count + 1""#,
    ] {
        assert!(output.contains(value), "{output}");
    }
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
    let config = tempfile::NamedTempFile::new().unwrap();
    for use_tabs in [false, true] {
        fs::write(
            config.path(),
            format!(r#"{{"printWidth":60,"useTabs":{use_tabs}}}"#),
        )
        .unwrap();
        let formatter =
            Formatter::from_path(std::path::Path::new("view.blade.php"), Some(config.path()))
                .unwrap();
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
    let code = r#"<div x-bind:class="{ 'text-gray-500': !enabled, 'bg-red-500': hasFailed, 'font-bold': isSelected }" x-init="start();setup()"></div>"#;
    let blade = stable(&format!("<main>\n@if($ready)\n{code}\n@endif\n</main>"));
    let html = stable(&format!("<main><section>{code}</section></main>"));
    assert_eq!(
        blade
            .replace("@if ($ready)", "<section>")
            .replace("@endif", "</section>"),
        html
    );
}

#[test]
fn preserves_ambiguous_code_and_component_php_bindings() {
    for value in [
        "broken?",
        "{{ $value }}",
        "@js($value)",
        "foo &amp;&amp; bar",
        "<?php echo $value; ?>",
    ] {
        for attribute in ["x-bind:class", "::class", "::style"] {
            let output = stable(&format!(r#"<x-button {attribute}="{value}" />"#));
            // Blade fragments may receive their own existing PHP formatting.
            assert!(output.contains(value), "{output}");
        }
    }
    let output = stable(r#"<x-button :count="$count+1" x-bind:disabled="count>1" />"#);
    assert!(output.contains(r#":count="$count + 1""#), "{output}");
    assert!(
        output.contains(r#"x-bind:disabled="count > 1""#),
        "{output}"
    );
    assert!(
        stable(r#"<div data-value="count+1" x-unknown="count+1"></div>"#)
            .contains(r#"data-value="count+1" x-unknown="count+1""#)
    );
}

#[test]
fn respects_ignored_markup_and_preserves_the_file_envelope() {
    let ignored = "<!-- prettier-ignore -->\n<div x-data=\"{ count:0 }\" x-show=\"count>1\"></div>";
    assert!(stable(ignored).contains(r#"x-data="{ count:0 }" x-show="count>1""#));
    let ignored_attribute = "<!-- prettier-ignore-attribute x-show -->\n<div x-show=\"count>1\" x-text=\"count+1\"></div>";
    let output = stable(ignored_attribute);
    assert!(output.contains(r#"x-show="count>1""#), "{output}");
    assert!(output.contains(r#"x-text="count + 1""#), "{output}");
    let ignored_escaped = "<!-- prettier-ignore-attribute ::class -->\n<x-button ::class=\"{danger:isDeleting}\" ::style=\"{color:'red'}\" />";
    let output = stable(ignored_escaped);
    assert!(
        output.contains(r#"::class="{danger:isDeleting}""#),
        "{output}"
    );
    assert!(output.contains(r#"::style="{ color: 'red' }""#), "{output}");
    let output = stable("\u{feff}---\ntitle: Example\n---\n<div x-show=\"count>1\"></div>");
    assert!(
        output.starts_with("\u{feff}---\ntitle: Example\n---\n"),
        "{output}"
    );
}

#[test]
fn respects_embedded_formatting_and_width_settings() {
    let config = tempfile::NamedTempFile::new().unwrap();
    fs::write(config.path(), r#"{"embeddedLanguageFormatting":"off"}"#).unwrap();
    let formatter =
        Formatter::from_path(std::path::Path::new("view.blade.php"), Some(config.path())).unwrap();
    assert!(
        formatter
            .format(r#"<div x-bind:class="x?'a':'b'"></div>"#)
            .unwrap()
            .contains(r#"x-bind:class="x?'a':'b'""#)
    );
    let escaped = r#"<x-button ::class="{danger:isDeleting}" ::style="{color:'red'}" />"#;
    assert_eq!(formatter.format(escaped).unwrap(), format!("{escaped}\n"));
    fs::write(
        config.path(),
        r#"{"printWidth":40,"useTabs":true,"semi":false}"#,
    )
    .unwrap();
    let formatter =
        Formatter::from_path(std::path::Path::new("view.blade.php"), Some(config.path())).unwrap();
    let output = formatter.format(r#"<main><div x-data="{ first: 'long first value', second: 'long second value' }"></div></main>"#).unwrap();
    assert!(output.contains("\n\t"), "{output}");
    assert!(output.contains("\n\t\t\tfirst:"), "{output}");
    assert_eq!(formatter.format(&output).unwrap(), output);
}

#[test]
fn keeps_quotes_and_multiline_ignored_values_stable() {
    let output = stable(
        r#"<div x-text="'Hello &quot;world&quot;'" x-bind:title="`He said &quot;hi&quot;`"></div>"#,
    );
    assert!(output.contains("&quot;"), "{output}");
    let source =
        "<!-- prettier-ignore -->\n<div x-data=\"{\n  count:0,\n  label:'hello'\n}\"></div>";
    assert!(stable(source).contains("{\n  count:0,\n  label:'hello'\n}"));
}

#[test]
fn distinguishes_alpine_blade_and_livewire_in_the_same_tag() {
    let blade = stable(
        r#"<x-list :count="$count??0" ::class="{active:count>0}" x-on:click="$wire.save(count+1)" wire:click="save( 1,2 )" />"#,
    );
    for expected in [
        r#":count="$count ?? 0""#,
        r#"::class="{ active: count > 0 }""#,
        r#"x-on:click="$wire.save(count + 1)""#,
        r#"wire:click="save( 1,2 )""#,
    ] {
        assert!(blade.contains(expected), "{blade}");
    }
    let livewire = stable(
        r#"<livewire:editor :document="$doc??$fallback" :key="$doc->id.'-editor'" wire:model.live="form.name" x-show="$wire.ready&&loaded" />"#,
    );
    for expected in [
        r#":document="$doc ?? $fallback""#,
        r#":key="$doc->id.'-editor'""#,
        r#"wire:model.live="form.name""#,
        r#"x-show="$wire.ready && loaded""#,
    ] {
        assert!(livewire.contains(expected), "{livewire}");
    }
}

#[test]
fn parses_supported_alpine_loop_headers_and_preserves_ambiguous_ones() {
    let output = stable(
        r#"<template x-for="(item,index) in rows.filter(row=>row.visible)" :key="item.id"><p x-if="index>0"></p></template>"#,
    );
    assert!(
        output.contains(r#"x-for="(item, index) in rows.filter((row) => row.visible)""#),
        "{output}"
    );
    assert!(output.contains(r#"x-if="index > 0""#), "{output}");

    for value in [
        "[key,value] in Object.entries(rows)",
        "item in rows?",
        "item in {{ $rows }}",
    ] {
        let output = stable(&format!(r#"<template x-for="{value}"><p></p></template>"#));
        assert!(output.contains(value), "{output}");
    }
}

#[test]
fn formats_alpine_data_around_blade_properties() {
    let source = concat!(
        "<main>\n@if($ready)\n",
        r#"<div x-data="{initial:@js( $initial ),open:@entangle( 'open' ).live,count:1+2}"></div>"#,
        "\n@endif\n</main>",
    );
    let formatted = stable(source);
    for expected in [
        "initial: @js($initial)",
        "open: @entangle('open').live",
        "count: 1 + 2",
    ] {
        assert!(formatted.contains(expected), "{formatted}");
    }
}

#[test]
fn keeps_alpine_source_when_a_blade_value_is_not_a_complete_property() {
    for value in [
        "{text:'@js($value)',count:1+2}",
        "{value:@js($value)+1,count:1+2}",
        "{value:@js($value).live,count:1+2}",
        "{text:{{ $text }},count:1+2}",
        "{value:@json($value),count:1+2}",
    ] {
        let output = stable(&format!(r#"<div x-data="{value}"></div>"#));
        assert!(output.contains(value), "{output}");
    }
}
