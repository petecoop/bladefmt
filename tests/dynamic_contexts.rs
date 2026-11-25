use bladefmt::{FormatResult, Formatter};

fn formatted(source: &str) -> String {
    let formatter = Formatter::new();
    let FormatResult::Formatted(output) = formatter.format_with_outcome(source).unwrap() else {
        panic!("template was skipped: {source}");
    };
    assert_eq!(formatter.format(&output).unwrap(), output);
    output
}

#[test]
fn svg_switch_arms_use_svg_layout_at_their_nesting_depth() {
    let source = r#"<svg {{ $attributes->class(["size-5"]) }} viewBox="{{ $viewBox }}">
@switch($provider->value)
@case("sentry")
<path d="M0 0L10 10" fill="currentColor"/>
@break
@default
<g><circle cx="1" cy="2" r="3"/></g>
@endswitch
</svg>"#;
    let output = formatted(source);
    let baseline = formatted(
        "<svg>\n<g>\n<g>\n<path d=\"M0 0L10 10\" fill=\"currentColor\"/>\n</g>\n</g>\n</svg>",
    );
    let path = |text: &str| {
        text.lines()
            .find(|line| line.contains("<path "))
            .unwrap()
            .to_owned()
    };
    assert_eq!(path(&output), path(&baseline));
    assert!(output.contains("@switch($provider->value)"));
    assert!(output.contains("@case('sentry')"));
    assert!(output.contains("@break"));
    assert!(output.contains("@endswitch"));
}
