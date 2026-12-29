//! Config files belong to users and plugins, so they can contain anything. Edits must never crash or change twice.
use airlink_conf::{Edit, Format, apply};
use proptest::prelude::*;
use serde_json::Value;

const FORMATS: [Format; 7] =
    [Format::File, Format::Properties, Format::Json, Format::Ini, Format::Yaml, Format::Xml, Format::Toml];

fn file() -> impl Strategy<Value = String> {
    let line = prop_oneof![
        prop::sample::select(vec![
            "server-port=25565",
            "motd=\\u00a7cHi",
            "# note",
            "[section]",
            "[a.b]",
            "a:",
            "  b: 1",
            "  - x",
            "  - ip: 0.0.0.0",
            "a: {b: 1}",
            "a: |",
            "\tb: 1",
            "{",
            "}",
            "\"a\": {\"b\": 1},",
            "<a><b x=\"1\">t</b></a>",
            "<a>",
            "</a>",
            "a = \"x\"",
            "a.b = 1",
            "key",
            "---",
            "=",
            ": :",
            "\u{feff}a=1",
        ])
        .prop_map(String::from),
        ".{0,40}",
    ];
    // A lone carriage return is not a line break in any of these formats.
    (prop::collection::vec(line, 0..14), any::<bool>()).prop_map(|(l, crlf)| {
        l.join("\n").replace('\r', "").split('\n').collect::<Vec<_>>().join(if crlf { "\r\n" } else { "\n" })
    })
}
fn edit() -> impl Strategy<Value = Edit> {
    let key = prop_oneof![
        prop::sample::select(vec![
            "server-port",
            "a",
            "a.b",
            "a.b.c",
            "a[0].b",
            "a.*.b",
            "section.key",
            "b",
            "",
            ".",
            "a[99999999]",
            "a..b",
        ])
        .prop_map(String::from),
        ".{0,20}",
    ];
    let value = prop_oneof![
        ".{0,20}".prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<bool>().prop_map(Value::from),
        Just(Value::Null),
        prop::sample::select(vec!["a\nb", "x: y", "#", "'", "\"", "<b>", "${x}", "$1", "\\"])
            .prop_map(Value::from),
    ];
    (key, value).prop_map(|(key, value)| Edit { key, value, only_if: None, regex: false })
}

proptest! {
    #![proptest_config(ProptestConfig { max_global_rejects: 1 << 30, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn edits_are_stable(f in file(), e in edit(), n in 0usize..7) {
        let once = apply(FORMATS[n], &f, std::slice::from_ref(&e));
        prop_assert_ne!(once.clone(), Err("the file cannot be read".into()), "a parser panicked");
        if let Ok(once) = once {
            // `file` replaces whole lines, so the new line may match again.
            prop_assume!(FORMATS[n] != Format::File);
            let twice = apply(FORMATS[n], &once, &[e]);
            prop_assert_eq!(twice, Ok(once), "{:?}", FORMATS[n]);
        }
    }
}
