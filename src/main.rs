mod sqlite_writer;

use std::fs::OpenOptions;

use sqlite_writer::{Database, Table, TableRow, TableValue};

fn main() {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open("test.db")
        .unwrap();
    let mut db = Database::open(Box::new(file), 0x1000, *b"Test", 0).unwrap();

    let mut table = Table::new(
        "test",
        "CREATE TABLE test(id INTEGER PRIMARY KEY ASC, value TEXT)",
        Some(0),
    );

    table.add_row(TableRow(vec![
        TableValue::Int(0),
        TableValue::Text("a".to_owned()),
    ]));
    table.add_row(TableRow(vec![
        TableValue::Int(1),
        TableValue::Text("b".to_owned()),
    ]));
    table.add_row(TableRow(vec![
        TableValue::Int(2),
        TableValue::Text("c".to_owned()),
    ]));

    db.write_table(table).unwrap();
    db.finish().unwrap();
}
