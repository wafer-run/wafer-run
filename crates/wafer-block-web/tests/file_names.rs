//! Which files of a site an address can mean, as a table that every program
//! which serves the same pages can be held to.

use serde::Deserialize;
use wafer_block_web::file_names;

#[derive(Deserialize)]
struct Row {
    path: String,
    names: Option<Vec<String>>,
}

#[test]
fn the_names_of_every_address_in_the_table() {
    let rows: Vec<Row> =
        serde_json::from_str(include_str!("live_page_names.json")).expect("the table");
    assert!(!rows.is_empty());
    for Row { path, names } in rows {
        assert_eq!(file_names(&path, "index.html"), names, "{path:?}");
    }
}

fn some(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(ToString::to_string).collect())
}

#[test]
fn the_index_file_has_the_name_it_is_given_without_outer_slashes() {
    for index in ["start.html", "/start.html", "/start.html/"] {
        assert_eq!(file_names("/", index), some(&["start.html"]), "{index}");
        assert_eq!(
            file_names("/docs", index),
            some(&["docs", "docs.html", "docs/start.html"]),
            "{index}"
        );
    }
}

#[test]
fn an_empty_index_file_is_index_html() {
    for index in ["", "/"] {
        assert_eq!(file_names("/", index), some(&["index.html"]), "{index:?}");
        assert_eq!(
            file_names("/docs", index),
            some(&["docs", "docs.html", "docs/index.html"]),
            "{index:?}"
        );
    }
}

#[test]
fn the_root_names_no_file_where_the_index_file_is_a_dotfile() {
    for index in [".index.html", ".app/index.html", "app/.index.html"] {
        assert_eq!(file_names("/", index), None, "{index}");
    }
    assert_eq!(
        file_names("/", ".well-known/index.html"),
        some(&[".well-known/index.html"])
    );
}
