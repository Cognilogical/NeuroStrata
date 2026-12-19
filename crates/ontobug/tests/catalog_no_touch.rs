use lbug::{Connection, Database, SystemConfig};
use ontobug::Catalog;

fn table_names(conn: &Connection<'_>) -> Vec<String> {
    let mut names = Vec::new();
    let rows = conn
        .query("CALL show_tables() RETURN *")
        .expect("show tables");
    for row in rows {
        let row = row.expect("table row");
        names.push(format!("{}", row[1]));
    }
    names.sort();
    names
}

#[test]
fn catalog_from_database_uninitialized_does_not_create_schema_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("catalog.lbdb");
    let db = std::sync::Arc::new(Database::new(&db_path, SystemConfig::default()).expect("db"));
    let conn = Connection::new(&db).expect("conn");
    assert!(table_names(&conn).is_empty(), "fresh database starts empty");

    let _catalog = Catalog::from_database_uninitialized(std::sync::Arc::clone(&db), &db_path);

    assert!(
        table_names(&conn).is_empty(),
        "read-only catalog construction must not run DDL"
    );

    _catalog.ensure_schema().expect("ensure schema");
    let reopened = Connection::new(&db).expect("reopened connection");
    let names = table_names(&reopened);
    assert!(
        names.contains(&"SchemaEntry".to_string()),
        "explicit schema initialization creates the registry table; tables: {names:?}"
    );
}
