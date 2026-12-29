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

#[test]
fn the_index_file_has_the_name_it_is_given() {
    assert_eq!(
        file_names("/", "start.html"),
        Some(vec!["start.html".to_string()])
    );
    assert_eq!(
        file_names("/docs/", "start.html"),
        Some(vec![
            "docs".to_string(),
            "docs.html".to_string(),
            "docs/start.html".to_string()
        ])
    );
}
