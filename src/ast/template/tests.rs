use super::*;
use crate::ast::{DirectiveEvent, EchoKind};

#[test]
fn parsed_template_keeps_each_branch_body_in_source_order() {
    let source = concat!(
        "<main>\r\n",
        "@if($show)\r\n",
        "<p>{{  $title }}</p>\r\n",
        "@else\r\n",
        "@foreach($labels as $label)\r\n",
        "<span>{{ $label }}</span>\r\n",
        "@endforeach\r\n",
        "@endif\r\n",
        "</main>\r\n",
    );
    let parsed = ParsedTemplate::parse(source, false).unwrap();
    let events: Vec<_> = parsed
        .tree
        .events()
        .map(|event| match event {
            DirectiveEvent::Boundary(index) => format!("boundary {index}"),
            DirectiveEvent::Content(BodyPart::Chunk { source, .. }) => (*source).to_owned(),
            DirectiveEvent::Content(BodyPart::Literal(_)) => {
                panic!("unexpected bare directive")
            }
        })
        .collect();
    assert_eq!(
        events,
        [
            "<main>\r\n",
            "boundary 0",
            "<p>{{  $title }}</p>\r\n",
            "boundary 1",
            "boundary 2",
            "<span>{{ $label }}</span>\r\n",
            "boundary 3",
            "boundary 4",
            "</main>\r\n",
        ]
    );
}

#[test]
fn recognizes_builtin_blocks_and_their_closing_directives() {
    for (opening, closing) in [
        ("@if($flag)", "@endif"),
        ("@unless($flag)", "@endunless"),
        ("@isset($value)", "@endisset"),
        ("@empty($items)", "@endempty"),
        ("@auth", "@endauth"),
        ("@guest('admin')", "@endguest"),
        ("@production", "@endproduction"),
        ("@env(['local', 'testing'])", "@endenv"),
        ("@hasSection('header')", "@endif"),
        ("@sectionMissing('header')", "@endif"),
        ("@hasstack('scripts')", "@endif"),
        ("@session('status')", "@endsession"),
        ("@context('canonical')", "@endcontext"),
        ("@error('email', 'login')", "@enderror"),
        ("@can('update', $model)", "@endcan"),
        ("@cannot('update', $model)", "@endcannot"),
        ("@canany(['edit', 'delete'], $model)", "@endcanany"),
        ("@for($i = 0; $i < 10; $i++)", "@endfor"),
        ("@foreach($items as $item)", "@endforeach"),
        ("@while($flag)", "@endwhile"),
        ("@once", "@endonce"),
        ("@component('alert')", "@endcomponent"),
        (
            "@componentFirst(['alert', 'fallback'])",
            "@endcomponentFirst",
        ),
        ("@slot('title')", "@endslot"),
        ("@section('content')", "@endsection"),
        ("@section('content')", "@show"),
        ("@section('content')", "@stop"),
        ("@section('content')", "@append"),
        ("@section('content')", "@overwrite"),
        ("@push('scripts')", "@endpush"),
        ("@pushOnce('scripts', 'id')", "@endpushOnce"),
        ("@prepend('scripts')", "@endprepend"),
        ("@prependOnce('scripts')", "@endprependOnce"),
        ("@pushIf($flag, 'scripts')", "@endPushIf"),
        ("@fragment('list')", "@endfragment"),
        ("@lang", "@endlang"),
    ] {
        let source = format!("{opening}\n<p>Hello</p>\n{closing}");
        let parsed = ParsedTemplate::parse(&source, false)
            .unwrap_or_else(|error| panic!("{opening}: {error:?}"));
        assert!(
            matches!(parsed.boundaries.as_slice(), [
            SyntaxBoundary { kind: BoundaryKind::Open, text: BoundaryText::Directive { source: open, .. }, .. },
            SyntaxBoundary { kind: BoundaryKind::Close(RelatedDirective { opening: 0, .. }), text: BoundaryText::Directive { source: close, .. }, .. },
        ] if *open == opening && *close == closing),
            "{source}"
        );
    }
}

#[test]
fn recognizes_builtin_leaf_directives_and_overloads() {
    for source in [
        "@extends('layout')",
        "@extendsFirst(['layout'])",
        "@parent",
        "@yield('page')",
        "@section('title', 'Hello')",
        "@slot('title', 'Hello')",
        "@include('view')",
        "@includeIf('view')",
        "@includeWhen($flag, 'view')",
        "@includeUnless($flag, 'view')",
        "@includeFirst(['view'])",
        "@includeIsolated('view', ['user' => $user])",
        "@each('view', $items, 'item')",
        "@stack('scripts')",
        "@inject('metrics', 'App\\Services\\Metrics')",
        "@props(['disabled' => false])",
        "@aware(['color' => 'gray'])",
        "@use('App\\Models\\Flight', 'FlightModel')",
        "@use(function App\\Helpers\\{format_currency, format_date})",
        "@use(const App\\Constants\\MAX_ATTEMPTS, 'MAX_TRIES')",
        "@dd($user)",
        "@dump($user)",
        "@unset($user)",
        "@php($value = 1)",
        "@csrf",
        "@method('PUT')",
        "@lang('Welcome')",
        "@choice('apples', 2)",
        "@vite('resources/js/app.js')",
        "@viteReactRefresh",
        "@fonts",
        "@fonts(['sans', 'mono'])",
        "@bool($flag)",
        "@class(['active' => $flag])",
        "@style(['color: red' => $flag])",
        "@checked($flag)",
        "@selected($flag)",
        "@disabled($flag)",
        "@readonly($flag)",
        "@required($flag)",
        "@js($data)",
        "@json($data)",
        "@break($flag)",
        "@continue",
    ] {
        let parsed = ParsedTemplate::parse(source, false)
            .unwrap_or_else(|error| panic!("{source}: {error:?}"));
        if let [Fragment::Directive { source: token, .. }] = parsed.fragments.as_slice() {
            assert_eq!(*token, source);
        } else {
            assert!(
                matches!(parsed.boundaries.as_slice(), [
                SyntaxBoundary { kind: BoundaryKind::Literal, text: BoundaryText::Directive { source: token, .. }, .. },
            ] if *token == source),
                "{source}"
            );
        }
    }
}

#[test]
fn branches_track_forelse_and_push_if_alternatives() {
    let source = concat!(
        "@forelse($items as $item)\n{{ $item }}\n@empty\nEmpty\n@endforelse\n",
        "@pushIf($ready, 'scripts')\nReady\n@elsePushIf($loading, 'scripts')\nLoading\n",
        "@elsePush('scripts')\nOther\n@endPushIf",
    );
    let parsed = ParsedTemplate::parse(source, false).unwrap();
    let switches: Vec<_> = parsed
        .boundaries
        .iter()
        .filter_map(|boundary| match (&boundary.kind, &boundary.text) {
            (BoundaryKind::Switch(related), BoundaryText::Directive { directive, .. }) => {
                Some((directive.name, related.opening, related.previous))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        switches,
        [("empty", 0, 0), ("elsePushIf", 4, 4), ("elsePush", 4, 5)]
    );
}

#[test]
fn detects_local_custom_pairs_and_ignores_opaque_closers() {
    let source = concat!(
        "@feature($one)\n",
        "{{-- @endfeature --}}\n",
        "@verbatim\n@endfeature\n@endverbatim\n",
        "@php\n$fake = '@endfeature';\n@endphp\n",
        "<a title=\"@endfeature\" @click = \"open=true\">Hello</a>\n",
        "{{ '@endfeature' }}\n",
        "@elsefeature\n",
        "Hidden\n",
        "@endfeature\n",
        "@feature($standalone)\n",
        "@unlessfeature\n",
        "@endfeature\n",
        "@widget\n",
        "Widget\n",
        "@endwidget\n",
        "@widget\n",
        "@notice\n",
        "{{-- @endnotice --}}\n",
        "@@endnotice\n",
    );
    let parsed = ParsedTemplate::parse(source, false).unwrap();
    let kinds: Vec<_> = parsed
        .boundaries
        .iter()
        .filter_map(|boundary| match &boundary.text {
            BoundaryText::Directive { directive, .. } => Some((
                directive.name,
                match boundary.kind {
                    BoundaryKind::Open => "open",
                    BoundaryKind::Switch(_) => "branch",
                    BoundaryKind::Close(_) => "close",
                    BoundaryKind::Literal => "leaf",
                    BoundaryKind::OpenCase { .. } => unreachable!(),
                },
            )),
            BoundaryText::BareCustomDirective(source) => Some((&source[1..], "bare")),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("feature", "open"),
            ("elsefeature", "branch"),
            ("endfeature", "close"),
            ("feature", "leaf"),
            ("unlessfeature", "open"),
            ("endfeature", "close"),
            ("widget", "open"),
            ("endwidget", "close"),
            ("widget", "bare"),
            ("notice", "bare"),
        ]
    );

    let source = "<x-input @ended = \"reset()\" :label=\"$label\" ::class=\"{ active }\" wire:click=\"save\">{{ $value }}</x-input>";
    let parsed = ParsedTemplate::parse(source, false).unwrap();
    assert!(matches!(
        parsed.fragments.as_slice(),
        [Fragment::Echo(Echo {
            kind: EchoKind::Escaped,
            expression: " $value ",
            ..
        })]
    ));
}

#[test]
fn lexes_verbatim_and_escaped_echoes_as_source_backed_nodes() {
    let source = r#"<p>@verbatim @if($example) {{ raw }} @endverbatim @{{ user.name }} @{!! raw !!} {!! $trusted !!}</p>"#;
    let parsed = ParsedTemplate::parse(source, false).unwrap();
    assert!(matches!(
        parsed.fragments.as_slice(),
        [
            Fragment::Verbatim("@verbatim @if($example) {{ raw }} @endverbatim"),
            Fragment::Echo(Echo {
                kind: EchoKind::Client,
                expression: " user.name ",
                ..
            }),
            Fragment::Echo(Echo {
                kind: EchoKind::EscapedRaw,
                expression: " raw ",
                ..
            }),
            Fragment::Echo(Echo {
                kind: EchoKind::Raw,
                expression: " $trusted ",
                ..
            }),
        ]
    ));
}

#[test]
fn errors_report_the_source_line_for_unmatched_or_unclosed_blocks() {
    for (source, expected_line) in [
        ("<main>\r\n@endplugin", 2),
        ("<main>\r\n@session('status')\r\n<p>Ready</p>", 2),
        (
            "<main>\r\n@pushIf($ready, 'scripts')\r\n@elsePush('scripts')\r\n@elsePushIf($loading, 'scripts')",
            4,
        ),
    ] {
        let error = ParsedTemplate::parse(source, false).err().unwrap();
        assert_eq!(error.line, Some(expected_line), "{source}: {error:?}");
    }
}

#[test]
fn recognizes_scoped_custom_names_and_owns_switch_cases() {
    let source = concat!(
        "@package::panel($visible)\n",
        "@switch($kind)\n",
        "@case(1)\nOne\n@break\n",
        "@case(2)\nTwo\n",
        "@default\nOther\n@endswitch\n",
        "@endpackage::panel\n",
        "@package::icon('home')",
    );
    let parsed = ParsedTemplate::parse(source, false).unwrap();
    assert!(matches!(parsed.boundaries[0].kind, BoundaryKind::Open));
    assert!(matches!(parsed.boundaries[1].kind, BoundaryKind::Open));
    assert!(matches!(
        parsed.boundaries[2].kind,
        BoundaryKind::OpenCase { switch: 1 }
    ));
    assert!(matches!(
        parsed.boundaries[4].kind,
        BoundaryKind::OpenCase { switch: 1 }
    ));
    assert!(matches!(parsed.boundaries[5].text, BoundaryText::Omitted));
    assert_eq!(parsed.boundaries[5].line, None);
    assert!(matches!(
        parsed.boundaries[6].kind,
        BoundaryKind::OpenCase { switch: 1 }
    ));
    assert!(matches!(
        parsed.boundaries[9].kind,
        BoundaryKind::Close(RelatedDirective { opening: 0, .. })
    ));
    assert!(
        matches!(parsed.boundaries[10].text, BoundaryText::Directive { ref directive, .. } if directive.name == "package::icon")
    );
}
