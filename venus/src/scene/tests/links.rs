use super::*;

#[test]
fn hyperlinks_follow_visible_heads_and_wide_cells() {
    let mut row = DrawRow {
        wrapped: false,
        wrap_continuation: false,
        cells: vec![
            draw_cell("A", CellWidth::Narrow, false),
            draw_cell("界", CellWidth::Wide, false),
            draw_cell("", CellWidth::SpacerTail, false),
            draw_cell("hidden", CellWidth::Narrow, false),
            draw_cell("B", CellWidth::Narrow, false),
            draw_cell("", CellWidth::SpacerHead, false),
        ],
    };
    for cell in &mut row.cells {
        cell.hyperlink = "https://example.com/exact?x=%26&y=2".into();
    }
    row.cells[2].hyperlink = "https://wrong-tail.invalid".into();
    row.cells[3].style.invisible = true;
    let links = row.hyperlinks(2).collect::<Vec<_>>();
    assert_eq!(links.len(), 2);
    assert_eq!((links[0].row, links[0].column, links[0].columns), (2, 0, 3));
    assert_eq!(links[0].uri, row.cells[0].hyperlink);
    assert!(links[0].contains(2, 2));
    assert!(!links[0].contains(2, 3));
    assert_eq!((links[1].column, links[1].columns), (4, 1));
}

/// Rows of narrow cells padded to `columns`; `true` marks a row that soft-wraps.
fn text_scene(columns: usize, rows: &[(&str, bool)]) -> Scene {
    let content = rows
        .iter()
        .enumerate()
        .map(|(index, (text, wrapped))| DrawRow {
            wrapped: *wrapped,
            wrap_continuation: index > 0 && rows[index - 1].1,
            cells: format!("{text:columns$}")
                .chars()
                .map(|c| draw_cell(&c.to_string(), CellWidth::Narrow, false))
                .collect(),
        })
        .collect::<Vec<_>>();
    Scene {
        revision: 1,
        columns: columns as u16,
        rows: content.len() as u16,
        screen: Screen::Primary,
        title: String::new(),
        working_directory: String::new(),
        graphics: SceneGraphics::default(),
        background: Color::default(),
        foreground: Color::default(),
        cursor: None,
        content,
    }
}

fn link_spans(scene: &Scene) -> Vec<(u16, u16, u16, String)> {
    scene
        .hyperlinks(true)
        .map(|link| (link.row, link.column, link.columns, link.uri.into_owned()))
        .collect()
}

#[test]
fn plain_text_links_trim_punctuation_and_unopened_brackets() {
    for (text, expected) in [
        ("see https://example.com/a.", Some("https://example.com/a")),
        ("(https://example.com/x)", Some("https://example.com/x")),
        (
            "https://e.org/Rust_(game),",
            Some("https://e.org/Rust_(game)"),
        ),
        ("[HTTP://localhost:5173/]", Some("HTTP://localhost:5173/")),
        ("'http://[::1]:3000/'", Some("http://[::1]:3000/")),
        ("xhttps://example.com", None),
        ("ftp://e.org file:///etc", None),
        ("https://user@example.com/", None),
        ("https://", None),
    ] {
        let scene = text_scene(40, &[(text, false)]);
        let links = link_spans(&scene);
        let Some(uri) = expected else {
            assert!(links.is_empty(), "{text:?}: {links:?}");
            continue;
        };
        let column = text.find(uri).unwrap() as u16;
        assert_eq!(
            links,
            [(0, column, uri.len() as u16, uri.into())],
            "{text:?}"
        );
        let link = scene.hyperlink_at(0, column + 1, true).unwrap();
        assert_eq!(link.uri, uri);
        assert!(
            scene
                .hyperlink_at(0, column + uri.len() as u16, true)
                .is_none()
        );
    }
}

#[test]
fn plain_text_links_join_soft_wrapped_rows_only() {
    let uri = "https://example.com/p";
    let wrapped = text_scene(14, &[("go https://exa", true), ("mple.com/p ok", false)]);
    assert_eq!(
        link_spans(&wrapped),
        [(0, 3, 11, uri.into()), (1, 0, 10, uri.into())]
    );
    assert_eq!(wrapped.hyperlink_at(1, 9, true).unwrap().uri, uri);
    assert!(wrapped.hyperlink_at(1, 10, true).is_none());

    let hard = text_scene(14, &[("go https://exa", false), ("mple.com/p ok", false)]);
    assert_eq!(link_spans(&hard), [(0, 3, 11, "https://exa".into())]);
}

#[test]
fn continued_top_row_skips_only_the_leading_uri_run() {
    let mut scene = text_scene(
        28,
        &[
            ("localhost:3000 https://e.org", false),
            ("localhost:3000", false),
        ],
    );
    let local = "http://localhost:3000";
    let later = "https://e.org";
    assert_eq!(
        link_spans(&scene),
        [
            (0, 0, 14, local.into()),
            (0, 15, 13, later.into()),
            (1, 0, 14, local.into()),
        ]
    );
    assert_eq!(scene.hyperlink_at(0, 0, true).unwrap().uri, local);
    assert_eq!(scene.hyperlink_at(1, 0, true).unwrap().uri, local);

    scene.content[0].wrap_continuation = true;
    assert_eq!(
        link_spans(&scene),
        [(0, 15, 13, later.into()), (1, 0, 14, local.into())]
    );
    assert!(scene.hyperlink_at(0, 0, true).is_none());
    assert_eq!(scene.hyperlink_at(0, 15, true).unwrap().uri, later);
    assert_eq!(scene.hyperlink_at(1, 0, true).unwrap().uri, local);

    let mut spaced = text_scene(14, &[(" https://e.org", false)]);
    spaced.content[0].wrap_continuation = true;
    assert_eq!(link_spans(&spaced), [(0, 1, 13, later.into())]);
    assert_eq!(spaced.hyperlink_at(0, 1, true).unwrap().uri, later);
}

#[test]
fn clipped_uri_run_crosses_rows_and_preserves_explicit_links() {
    let mut scene = text_scene(14, &[("abcdefghijklmn", true), ("/https://e.org", false)]);
    scene.content[0].wrap_continuation = true;
    let explicit = "https://explicit.invalid/";
    scene.content[0].cells[0].hyperlink = explicit.into();

    let links: Vec<_> = scene.hyperlinks(false).map(|link| link.uri).collect();
    assert_eq!(links, [explicit]);
    assert_eq!(scene.hyperlink_at(0, 0, false).unwrap().uri, explicit);
    assert!(scene.hyperlink_at(1, 1, false).is_none());
}

#[test]
fn wrapped_bottom_row_skips_only_the_trailing_uri_run() {
    let text = "https://e.org https://example.org/a";
    let mut scene = text_scene(text.len(), &[(text, false)]);
    let earlier = (0, 0, 13, "https://e.org".to_owned());
    assert_eq!(
        link_spans(&scene),
        [earlier.clone(), (0, 14, 21, "https://example.org/a".into())]
    );
    scene.content[0].wrapped = true;
    assert_eq!(link_spans(&scene), [earlier]);
    assert!(scene.hyperlink_at(0, 14, false).is_none());
}

#[test]
fn bottom_clipping_covers_every_row_of_the_target() {
    let mut scene = text_scene(11, &[("https://exa", true), ("mple.org/ab", true)]);
    scene.content[1].wrap_continuation = false;
    assert_eq!(link_spans(&scene), [(0, 0, 11, "https://exa".into())]);
    scene.content[1].wrap_continuation = true;
    assert!(link_spans(&scene).is_empty());
    assert!(scene.hyperlink_at(0, 0, false).is_none());
    assert!(scene.hyperlink_at(1, 0, false).is_none());
}

#[test]
fn bottom_clipping_precedes_port_matching_and_trimming() {
    let local = text_scene(14, &[("localhost:3000", false)]);
    let uri = "http://localhost:3000";
    assert_eq!(link_spans(&local), [(0, 0, 14, uri.into())]);
    let mut wide = text_scene(14, &[("https://e.org", true)]);
    wide.content[0].cells[13] = draw_cell("", CellWidth::SpacerHead, false);
    assert_eq!(link_spans(&wide), [(0, 0, 13, "https://e.org".into())]);
    for text in [
        "localhost:300",
        "localhost:3000",
        "localhost:3000.",
        "localhost:3000,xyz",
        "https://example.org/a.",
        "https://example.org/a)",
    ] {
        let scene = text_scene(text.len(), &[(text, true)]);
        assert!(link_spans(&scene).is_empty(), "{text}");
    }
}

#[test]
fn both_edges_preserve_complete_and_explicit_links() {
    let mut through = text_scene(13, &[("https://a.org", true); 3]);
    through.content[0].wrap_continuation = true;
    assert!(link_spans(&through).is_empty());
    let explicit = "https://explicit.invalid/";
    through.content[2].cells[12].hyperlink = explicit.into();
    assert_eq!(link_spans(&through), [(2, 12, 1, explicit.into())]);
    assert_eq!(through.hyperlink_at(2, 12, false).unwrap().uri, explicit);

    let text = "https://a.org https://b.org https://c.org";
    let mut scene = text_scene(text.len(), &[(text, true)]);
    scene.content[0].wrap_continuation = true;
    assert_eq!(link_spans(&scene), [(0, 14, 13, "https://b.org".into())]);
}

#[test]
fn explicit_links_and_non_uri_cells_bound_plain_text_links() {
    let mut scene = text_scene(40, &[("a https://e.org/x b https://f.org/y", false)]);
    scene.content[0].cells[16].hyperlink = "https://explicit.invalid/".into();
    assert_eq!(
        link_spans(&scene),
        [
            (0, 16, 1, "https://explicit.invalid/".into()),
            (0, 20, 15, "https://f.org/y".into()),
        ]
    );
    assert!(scene.hyperlink_at(0, 3, true).is_none());

    let row = &mut scene.content[0];
    row.cells[15] = draw_cell("界", CellWidth::Wide, false);
    row.cells[16] = draw_cell("", CellWidth::SpacerTail, false);
    row.cells[33].style.invisible = true;
    assert_eq!(
        link_spans(&scene),
        [
            (0, 2, 13, "https://e.org".into()),
            (0, 20, 13, "https://f.org".into()),
        ]
    );
}

#[test]
fn bare_loopback_hosts_link_over_http_only_when_enabled() {
    for (text, expected) in [
        ("on localhost:3000 now", Some("localhost:3000")),
        ("Open localhost:3000.", Some("localhost:3000")),
        ("LocalHost:8080/app/x.", Some("LocalHost:8080/app/x")),
        ("(127.0.0.1:65535)", Some("127.0.0.1:65535")),
        ("127.0.0.1:1/", Some("127.0.0.1:1/")),
        ("'[::1]:5173',", Some("[::1]:5173")),
        ("[::1]:443/a/(b)]", Some("[::1]:443/a/(b)")),
        (
            "localhost:0 localhost:65536 localhost:03000 localhost:12345678901",
            None,
        ),
        ("a:3000 1:2 foo.localhost:3000 git@localhost:3000", None),
        ("10.127.0.0.1:80 localhost:3000abc", None),
        ("localhost:3000.5 localhost:3000.example", None),
        (
            "ftp://localhost:21 x-localhost:1 x_localhost:1 ::localhost:1 [fe80::1]:80 ::ffff:127.0.0.1:80",
            None,
        ),
    ] {
        let scene = text_scene(96, &[(text, false)]);
        assert_eq!(scene.hyperlinks(false).count(), 0, "{text:?}");
        let Some(matched) = expected else {
            assert_eq!(link_spans(&scene), [], "{text:?}");
            continue;
        };
        let (column, target) = (
            text.find(matched).unwrap() as u16,
            format!("http://{matched}"),
        );
        assert_eq!(
            link_spans(&scene),
            [(0, column, matched.len() as u16, target.clone())],
            "{text:?}"
        );
        assert_eq!(scene.hyperlink_at(0, column, true).unwrap().uri, target);
        assert!(scene.hyperlink_at(0, column, false).is_none());
    }

    // A loopback host inside a scheme URL is part of that URL, never a second link.
    for text in ["http://localhost:3000", "https://e.org/?to=localhost:3000"] {
        let scene = text_scene(40, &[(text, false)]);
        assert_eq!(link_spans(&scene), [(0, 0, text.len() as u16, text.into())]);
    }

    // Turning loopback detection off leaves scheme URLs and explicit links alone.
    let mut scene = text_scene(40, &[("a https://e.org/x b localhost:3000", false)]);
    scene.content[0].cells[0].hyperlink = "https://explicit.invalid/".into();
    let off: Vec<_> = scene
        .hyperlinks(false)
        .map(|link| (link.column, link.uri.into_owned()))
        .collect();
    assert_eq!(
        off,
        [
            (0, "https://explicit.invalid/".to_string()),
            (2, "https://e.org/x".to_string()),
        ]
    );

    let wrapped = text_scene(15, &[("go localhost:30", true), ("00/x ok", false)]);
    let target = "http://localhost:3000/x";
    assert_eq!(
        link_spans(&wrapped),
        [(0, 3, 12, target.into()), (1, 0, 4, target.into())]
    );
}
