use lbug::{Connection, Database, SystemConfig, Value};

#[test]
fn caller_connection_parameterized_dml_rolls_back_inside_explicit_tx() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("tx_spike.lbdb");
    let db = Database::new(&db_path, SystemConfig::default()).expect("db");
    let conn = Connection::new(&db).expect("conn");

    conn.query("CREATE NODE TABLE Spike(id STRING, PRIMARY KEY(id))")
        .expect("create table");
    conn.query("BEGIN TRANSACTION").expect("begin");

    let mut stmt = conn.prepare("CREATE (:Spike {id: $id})").expect("prepare");
    conn.execute(
        &mut stmt,
        vec![("id", Value::String("spike-1".to_string()))],
    )
    .expect("parameterized insert");

    let before = match conn
        .query("MATCH (n:Spike) RETURN count(n)")
        .expect("count before")
        .next()
        .expect("row before")
        .expect("tuple before")
        .first()
        .expect("value before")
    {
        Value::Int64(n) => *n,
        other => panic!("expected Int64 count, got {other:?}"),
    };
    assert_eq!(before, 1, "row visible before rollback");

    conn.query("ROLLBACK").expect("rollback");

    let after = match conn
        .query("MATCH (n:Spike) RETURN count(n)")
        .expect("count after")
        .next()
        .expect("row after")
        .expect("tuple after")
        .first()
        .expect("value after")
    {
        Value::Int64(n) => *n,
        other => panic!("expected Int64 count, got {other:?}"),
    };
    assert_eq!(after, 0, "parameterized DML must roll back");
}
