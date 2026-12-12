use super::*;
use flate2::{write::GzEncoder, Compression};
use serde_json::{json, Value};

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut writer = GzEncoder::new(Vec::new(), Compression::fast());
    writer.write_all(bytes).unwrap();
    writer.finish().unwrap()
}

#[test]
fn compares_reordered_files_with_exact_composite_keys_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let before = dir.path().join("before.csv");
    let after = dir.path().join("after.csv.gz");
    let report = dir.path().join("changes.json");
    // The first two keys collide if someone concatenates them with '|'.
    fs::write(
        &before,
        b"\xef\xbb\xbfvalue,id,part\r\n\\N,a|b,c\r\n\"\",a,b|c\r\n\"lost\",missing,2\r\n",
    )
    .unwrap();
    let mut members = gzip(b"part,value,id\nb|c,\"\",a\nc,\"\\N\",a|b\n3,\"new\n");
    members.extend(gzip("line 雪\",added".as_bytes()));
    fs::write(&after, members).unwrap();
    let summary = compare_files(
        &before,
        &after,
        &["id".into(), "part".into()],
        false,
        &report,
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(
        summary,
        FileComparison {
            added: 1,
            missing: 1,
            changed: 1,
            unchanged: 1
        }
    );
    let output: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(output["columns"], json!(["value", "id", "part"]));
    assert_eq!(output["keys"], json!(["id", "part"]));
    for name in ["added", "missing", "changed", "unchanged"] {
        assert_eq!(output[name], 1);
    }
    let differences = output["differences"].as_array().unwrap();
    assert_eq!(differences.len(), 3);
    assert!(differences.contains(&json!({"kind":"changed","key":["a|b","c"],"before":[null,"a|b","c"],"after":["\\N","a|b","c"]})));
    assert!(differences.contains(&json!({"kind":"added","key":["added","3"],"before":null,"after":["new\nline 雪","added","3"]})));
    assert!(differences.contains(&json!({"kind":"missing","key":["missing","2"],"before":["lost","missing","2"],"after":null})));
}

#[test]
fn tsv_accepts_an_empty_table_and_quoted_cells_spanning_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty.tsv");
    let data = dir.path().join("input.tsv");
    let output = dir.path().join("changes.json");
    let text = format!("{}\t\"line\"\r\nmore", "A".repeat(CHUNK));
    fs::write(&empty, "id\tvalue\n").unwrap();
    fs::write(
        &data,
        format!("id\tvalue\n1\t\"{}\"", text.replace('"', "\"\"")),
    )
    .unwrap();
    let summary = compare_files(
        &empty,
        &data,
        &["id".into()],
        true,
        &output,
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(summary.added, 1);
    let report: Value = serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
    assert_eq!(report["differences"][0]["after"], json!(["1", text]));
}

#[test]
fn malformed_rows_duplicates_null_keys_and_damaged_gzip_never_publish() {
    let dir = tempfile::tempdir().unwrap();
    let valid = dir.path().join("input.csv");
    let invalid = dir.path().join("invalid.csv");
    let destination = dir.path().join("never.json");
    fs::write(&valid, "id,value\n1,original\n").unwrap();
    let keys = ["id".to_owned()];
    let mut corrupt = gzip(b"id,value\n1,ok\n");
    corrupt.pop();
    for candidate in [
        b"id,value\n1,ok\n1,duplicate".to_vec(),
        b"id,value\n1,ok\n\\N,missing".to_vec(),
        b"id,value\n1,ok\n2,\"partial".to_vec(),
        b"id,value\n1,ok\n2".to_vec(),
        b"id,value\n1,\xff".to_vec(),
        b"id,id\n1,2\n".to_vec(),
        b"id,other\n1,2\n".to_vec(),
        format!(
            "id,value\n1,{}",
            "a".repeat(crate::postgres::transfer::csv::MAX_FIELD_BYTES + 1)
        )
        .into_bytes(),
        corrupt,
    ] {
        fs::write(&invalid, candidate).unwrap();
        for (a, b) in [(&valid, &invalid), (&invalid, &valid)] {
            assert!(
                compare_files(a, b, &keys, false, &destination, &Cancellation::default()).is_err()
            );
            assert!(!destination.exists());
        }
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn cancellation_and_existing_destinations_leave_files_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.csv");
    let output = dir.path().join("changes.json");
    fs::write(&input, "id\n1\n").unwrap();
    let keys = ["id".to_owned()];
    let cancelled = Cancellation::default();
    assert!(cancelled.cancel());
    assert!(compare_files(&input, &input, &keys, false, &output, &cancelled).is_err());
    assert!(!output.exists());
    fs::write(&output, b"previous").unwrap();
    assert!(compare_files(
        &input,
        &input,
        &keys,
        false,
        &output,
        &Cancellation::default()
    )
    .is_err());
    assert_eq!(fs::read(&output).unwrap(), b"previous");
    assert!(compare_files(
        &input,
        &input,
        &keys,
        false,
        &input,
        &Cancellation::default()
    )
    .is_err());
    assert_eq!(fs::read(input).unwrap(), b"id\n1\n");
}

#[cfg(unix)]
#[test]
fn refuses_devices_and_symbolic_links_and_detects_a_replaced_source() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.csv");
    let link = dir.path().join("link");
    let output = dir.path().join("changes.json");
    fs::write(&input, "id\n1\n").unwrap();
    symlink(&input, &link).unwrap();
    let keys = ["id".to_owned()];
    for source in [link.as_path(), Path::new("/dev/null"), dir.path()] {
        assert!(compare_files(
            source,
            &input,
            &keys,
            false,
            &output,
            &Cancellation::default()
        )
        .is_err());
    }
    assert!(!output.exists());
    assert!(compare_files(
        &input,
        &input,
        &keys,
        false,
        &link,
        &Cancellation::default()
    )
    .is_err());
    assert_eq!(fs::read(&input).unwrap(), b"id\n1\n");
    let source = Source::open(&input).unwrap();
    fs::rename(&input, dir.path().join("old")).unwrap();
    fs::write(&input, "id\n2\n").unwrap();
    assert!(source.verify().is_err());
}

#[test]
fn expanded_input_limit_applies_even_to_a_tiny_gzip_member() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv.gz");
    fs::write(&path, gzip(b"id\n1\n")).unwrap();
    let source = Source::open(&path).unwrap();
    let cancel = Cancellation::default();
    let mut input = source.input(&CsvOptions::default(), &cancel).unwrap();
    input.expanded = MAX_FILE;
    assert_eq!(input.record().unwrap_err(), LARGE);
}

#[test]
fn converts_large_gzip_to_typed_cql_without_using_grid_rows() {
    use crate::backend::dataset::Dataset;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("input.gz");
    let destination = dir.path().join("out.cql");
    let grid = Dataset {
        columns: vec!["id".into(), "name".into()],
        types: vec!["bigint".into(), "text".into()],
        truncated: true,
        ..Default::default()
    };
    let mut bytes = String::from("id\tname\n1\t\\N\n2\t\"\\N\"\n");
    for i in 3..=10001 {
        bytes.push_str(&format!("{i}\tIt's ok\n"));
    }
    fs::write(&source, gzip(bytes.as_bytes())).unwrap();
    let convert = || {
        file_insert_script(
            &source,
            true,
            &grid,
            ScriptTarget {
                engine: "Cassandra",
                namespace: "ks",
                table: "items",
            },
            &destination,
            &Cancellation::default(),
        )
    };
    assert_eq!(convert().unwrap(), 10001);
    let sql = fs::read_to_string(&destination).unwrap();
    assert_eq!(sql.lines().count(), 10001);
    assert!(sql.contains("VALUES (1, NULL);"));
    assert!(sql.contains("VALUES (2, '\\N');"));
    assert!(sql.ends_with("VALUES (10001, 'It''s ok');\n"));
    assert!(convert().is_err());
    assert_eq!(fs::read_to_string(&destination).unwrap(), sql);
}

#[test]
fn script_rejects_mismatched_headers_bad_late_values_and_cancellation_without_partial_output() {
    use crate::backend::dataset::Dataset;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.csv");
    let destination = dir.path().join("out.sql");
    let grid = Dataset {
        columns: vec!["id".into()],
        types: vec!["integer".into()],
        ..Default::default()
    };
    let token = Cancellation::default();
    let convert = || {
        file_insert_script(
            &source,
            false,
            &grid,
            ScriptTarget {
                engine: "SQLite",
                namespace: "",
                table: "items",
            },
            &destination,
            &token,
        )
    };
    for input in [
        "wrong\n1",
        "id\n1\n2,3",
        "id\n1\n3); DROP TABLE items;",
        "id\n1\n\"2",
        "id\n",
    ] {
        fs::write(&source, input).unwrap();
        assert!(convert().is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    fs::write(&source, "id\n1").unwrap();
    token.cancel();
    assert!(convert().is_err());
    assert!(!destination.exists());
}
