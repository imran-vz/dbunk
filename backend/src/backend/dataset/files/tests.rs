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

#[test]
fn structured_exports_round_trip_across_batches_and_compare_by_name() {
    use crate::backend::table_stream::{self, Format};
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let columns = vec!["id".to_string(), "A < B & C".to_string()];
    let values = [
        None,
        Some(""),
        Some("\\N"),
        Some(" 雪\r\n<&'\" "),
        Some("a\0b"),
        Some("000123456789012345678901234567890"),
        Some("=SUM(A1:A2)"),
        Some("_x001F_ ⛄ _x005F_x000A_"),
    ];
    let row = |i: usize| {
        vec![
            Some(i.to_string()),
            values[i % values.len()].map(str::to_owned),
        ]
    };
    for (format, name) in [
        (Format::Json, "test.json.gz"),
        (Format::Xlsx, "test.xlsx"),
        (Format::Xml, "test.xml.gz"),
        (Format::JsonLines, "test.jsonl.gz"),
        (Format::Parquet, "test.parquet"),
    ] {
        let path = dir.path().join(name);
        let result = table_stream::export(
            rt.handle(),
            &path,
            format,
            name.ends_with(".gz"),
            &Cancellation::default(),
            |sink| async {
                let mut stream = sink.start(columns.clone())?;
                for i in 0..4100 {
                    stream.push(row(i)).await?;
                }
                stream.finish().await
            },
        )
        .unwrap();
        assert_eq!(result.rows, 4100);
        let total = visit_import(
            &path,
            false,
            None,
            &Cancellation::default(),
            |names, n, record| {
                assert_eq!(names, columns);
                assert_eq!(record, row(n as usize - 1));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(total, 4100);
    }
    let summary = compare_files(
        &dir.path().join("test.xml.gz"),
        &dir.path().join("test.parquet"),
        &["id".into()],
        false,
        &dir.path().join("comparison.json"),
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!(
        summary,
        FileComparison {
            unchanged: 4100,
            ..Default::default()
        }
    );
}

#[test]
fn json_lines_preserves_number_spelling_and_reorders_keys_for_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.ndjson");
    fs::write(
        &path,
        r#"{"id":1234567890123456789,"name":null}
{"name":"O'Brien","id":2}"#,
    )
    .unwrap();
    let grid = crate::backend::dataset::Dataset {
        columns: vec!["id".into(), "name".into()],
        types: vec!["bigint".into(), "text".into()],
        ..Default::default()
    };
    let dest = dir.path().join("test.cql");
    let target = ScriptTarget {
        engine: "Cassandra",
        namespace: "ks",
        table: "people",
    };
    assert_eq!(
        file_insert_script(&path, false, &grid, target, &dest, &Cancellation::default()).unwrap(),
        2
    );
    let sql = fs::read_to_string(dest).unwrap();
    assert!(sql.contains("VALUES (1234567890123456789, NULL)"));
    assert!(sql.contains("VALUES (2, 'O''Brien')"));
}

#[test]
fn structured_ranges_reject_invalid_tails_and_untrusted_markup() {
    let dir = tempfile::tempdir().unwrap();
    for (name,content) in [
        ("in.xml","<!DOCTYPE table><table><columns><column>id</column></columns><row><cell>1</cell></row></table>"),
        ("in.xml","<table><columns><column>id</column></columns><row><cell>1</cell></row></table><row/>"),
        ("in.xml","<table><columns><column>id</column></columns><row><cell>1</cell></row>"),
        ("in.jsonl","{\"id\":1}\n{\"id\":2,\"id\":3}"),
        ("in.jsonl","{\"id\":1}\n{\"id\":{}}"),
        ("in.parquet","PAR1xxxxxxxxPAR1")
    ] {
        let path=dir.path().join(name);
        fs::write(&path,content).unwrap();
        assert!(review_rows(&path,false,Some(1..=1),&Cancellation::default()).is_err());
    }
}

#[test]
fn json_array_finds_quoted_boundaries_and_checks_every_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.json.gz");
    let data = br#"[{"id": 18446744073709551615, "s":"},]"},
                  {"s":null,"id":0.00100}]"#;
    fs::write(&path, gzip(data)).unwrap();
    let read = || review_rows(&path, false, None, &Cancellation::default());
    let (data, _) = read().unwrap();
    assert_eq!(
        data.rows[0],
        [Some("18446744073709551615".into()), Some("},]".into())]
    );
    assert_eq!(data.rows[1], [Some("0.00100".into()), None]);
    for bad in [r#"[{"id":1},]"#, r#"[{"id":1}] {}"#, r#"[{"id":1}"#] {
        fs::write(&path, gzip(bad.as_bytes())).unwrap();
        assert!(read().is_err());
    }
}

#[test]
fn single_sheet_import_requires_exact_headers_and_preserves_text_only_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.xlsx");
    let mut book = rust_xlsxwriter::Workbook::new();
    let sheet = book.add_worksheet();
    for (r, values) in [["code", "label"], ["0005", "a\tb"], ["0006", "\\N"]]
        .iter()
        .enumerate()
    {
        for (c, value) in values.iter().enumerate() {
            sheet.write_string(r as u32, c as u16, *value).unwrap();
        }
    }
    book.save(&path).unwrap();
    let read = || review_rows(&path, true, None, &Cancellation::default());
    let (table, total) = read().unwrap();
    assert_eq!(table.columns, ["code", "label"]);
    assert_eq!(total, 2);
    assert_eq!(table.rows[0], [Some("0005".into()), Some("a\tb".into())]);
    assert_eq!(table.rows[1], [Some("0006".into()), None]);
    book.add_worksheet()
        .write_string(0, 0, "unrelated")
        .unwrap();
    book.save(&path).unwrap();
    assert!(read().err().unwrap().contains("exactly one"));
}

#[test]
fn split_exports_preserve_exact_rows_across_parts_and_nondefault_delimiters() {
    use crate::backend::{
        export_configurations::ExportCompression,
        table_stream::{self, Format},
    };
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let row = |n: usize| {
        vec![
            Some(n.to_string()),
            match n % 3 {
                0 => None,
                1 => Some("\\N".into()),
                _ => Some("雪\n\t,<&>".into()),
            },
        ]
    };
    for (format, count) in [
        (Format::Csv, 10000),
        (Format::Tsv, 10001),
        (Format::JsonLines, 10001),
        (Format::Json, 10001),
        (Format::Xlsx, 10001),
        (Format::Xml, 10001),
        (Format::Parquet, 10001),
    ] {
        let path = dir.path().join(format!("table.{}.zip", format.extension()));
        let published = table_stream::export_with_compression(
            rt.handle(),
            &path,
            format,
            ExportCompression::Zip10k,
            &Cancellation::default(),
            |sink| async {
                let mut stream = sink.start(vec!["k".into(), "text".into()])?;
                for i in 0..count {
                    stream.push(row(i)).await?;
                }
                stream.finish().await
            },
        )
        .unwrap();
        assert_eq!(published.rows, count as u64);
        let archive = zip::ZipArchive::new(File::open(&path).unwrap()).unwrap();
        assert_eq!(archive.len(), if count == 10000 { 2 } else { 3 });
        let total = visit_import(
            &path,
            !matches!(format, Format::Tsv),
            None,
            &Cancellation::default(),
            |names, n, values| {
                assert_eq!(names, ["k", "text"]);
                assert_eq!(values, row(n as usize - 1));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(total, count as u64);
    }
}

#[test]
fn split_input_rejects_missing_members_bad_counts_and_changes_after_the_selected_range() {
    use zip::write::SimpleFileOptions;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.zip");
    for (part, second) in [
        ("part-00003.csv", "id\n2\n"),
        ("part-00002.csv", "wrong\n2\n"),
        ("part-00002.csv", "id\n"),
        ("../input.csv", "id\n2\n"),
    ] {
        let mut file = zip::ZipWriter::new(File::create(&path).unwrap());
        for (name, body) in [
            ("part-00001.csv", "id\n1\n"),
            (part, second),
            (
                "table.json",
                r#"{"version":1,"format":"csv","columns":["id"],"rows":2,"rows_per_file":1}"#,
            ),
        ] {
            file.start_file(name, SimpleFileOptions::default()).unwrap();
            file.write_all(body.as_bytes()).unwrap();
        }
        file.finish().unwrap();
        assert!(review_rows(&path, false, Some(1..=1), &Cancellation::default()).is_err());
        assert!(!dir.path().join("input.csv").exists());
    }
}

#[test]
fn full_table_pins_compare_reordered_columns_beyond_grid_and_never_publish_duplicate_keys() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let pin = |reorder: bool, duplicate: bool| {
        TablePin::capture(
            runtime.handle(),
            &Cancellation::default(),
            |sink| async move {
                let mut cols = vec!["id".into(), "value".into()];
                if reorder {
                    cols.reverse();
                }
                let mut writer = sink.start(cols)?;
                for n in 0..10004 {
                    let mut row = vec![
                        Some(n.to_string()),
                        if reorder && n == 10003 {
                            None
                        } else {
                            Some("\\N".into())
                        },
                    ];
                    if reorder {
                        row.reverse();
                    }
                    writer.push(row).await?;
                }
                if duplicate {
                    writer.push(vec![Some("0".into()), None]).await?;
                }
                writer.finish().await
            },
        )
        .unwrap()
    };
    let first = pin(false, false);
    let second = pin(true, false);
    let path = dir.path().join("whole.json");
    let report = compare_tables(
        &first,
        &second,
        &["id".into()],
        &path,
        &Cancellation::default(),
    )
    .unwrap();
    assert_eq!((report.changed, report.unchanged), (1, 10003));
    let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["differences"][0]["before"][1], "\\N");
    assert!(json["differences"][0]["after"][1].is_null());
    let refused = dir.path().join("duplicate.json");
    assert!(compare_tables(
        &first,
        &pin(false, true),
        &["id".into()],
        &refused,
        &Cancellation::default()
    )
    .is_err());
    assert!(!refused.exists());
}

#[test]
fn missing_keys_keep_source_values_and_skip_changed_existing_rows() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let token = Cancellation::default();
    let read = |target: bool| {
        TablePin::capture(rt.handle(), &token, |sink| async move {
            if target {
                let mut writer = sink.start(vec!["payload".into(), "k".into()])?;
                for key in ["a", "c", "x"] {
                    writer
                        .push(vec![Some("changed".into()), Some(key.into())])
                        .await?;
                }
                writer.finish().await
            } else {
                let mut writer = sink.start(vec!["k".into(), "payload".into()])?;
                for (k, value) in [
                    ("a", Some("1")),
                    ("b", None),
                    ("c", Some("3")),
                    ("d", Some("\\N")),
                ] {
                    writer
                        .push(vec![Some(k.into()), value.map(str::to_owned)])
                        .await?;
                }
                writer.finish().await
            }
        })
        .unwrap()
    };
    let source = read(false);
    let target = read(true);
    let keys = ["k".into()];
    use TableSubset::*;
    let choose =
        |selection| select_rows(rt.handle(), &source, &target, &keys, selection, &token).unwrap();
    for (subset, expected) in [
        (ChangedSource, vec![("a", "1"), ("c", "3")]),
        (ChangedCurrent, vec![("changed", "a"), ("changed", "c")]),
        (CurrentOnly, vec![("changed", "x")]),
    ] {
        let selection = choose(subset);
        let mut seen = 0;
        selection
            .visit(None, &token, |columns, _, row| {
                assert_eq!(
                    columns,
                    if subset == ChangedSource {
                        source.columns()
                    } else {
                        target.columns()
                    }
                );
                let (a, b) = expected[seen];
                assert_eq!(row, [Some(a.to_owned()), Some(b.to_owned())]);
                seen += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, expected.len());
    }
    let updates = choose(ChangedSource);
    let mut selected = vec![
        vec![Some("changed".into()), Some("c".into())],
        vec![Some("changed".into()), Some("a".into())],
    ];
    assert_eq!(
        updates
            .matched_updates(target.columns(), &selected, &token)
            .unwrap(),
        vec![vec![(0, Some("3".into()))], vec![(0, Some("1".into()))]]
    );
    selected[1][0] = None;
    assert!(updates
        .matched_updates(target.columns(), &selected, &token)
        .is_err());
    selected[1] = selected[0].clone();
    assert!(updates
        .matched_updates(target.columns(), &selected, &token)
        .is_err());
    selected[1][1] = Some("x".into());
    assert!(updates
        .matched_updates(target.columns(), &selected, &token)
        .is_err());
    let reverse = choose(ChangedCurrent);
    assert_eq!(
        reverse
            .matched_updates(
                source.columns(),
                &[vec![Some("a".into()), Some("1".into())]],
                &token
            )
            .unwrap(),
        vec![vec![(1, Some("changed".into()))]]
    );
    assert_eq!(choose(NewOrChanged).rows(), 4);
    assert_eq!(choose(Unchanged).rows(), 0);
    assert_eq!(
        select_rows(rt.handle(), &source, &source, &keys, Unchanged, &token)
            .unwrap()
            .rows(),
        4
    );
    let diff = choose(SourceOnly);
    let temp = tempfile::tempdir().unwrap();
    let export = temp.path().join("selected.csv");
    use crate::backend::table_stream;
    let file = table_stream::export(
        rt.handle(),
        &export,
        table_stream::Format::Csv,
        false,
        &Cancellation::default(),
        |sink| diff.replay(sink),
    )
    .unwrap();
    assert_eq!(file.rows, 2);
    assert_eq!(
        std::fs::read_to_string(export).unwrap(),
        "\"k\",\"payload\"\n\"b\",\\N\n\"d\",\"\\N\"\n"
    );
    let mut rows = vec![];
    diff.visit(None, &token, |columns, _, values| {
        assert_eq!(columns, ["k", "payload"]);
        rows.push(values);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        rows,
        vec![
            vec![Some("b".into()), None],
            vec![Some("d".into()), Some("\\N".into())]
        ]
    );
    assert_eq!(
        select_rows(
            rt.handle(),
            &source,
            &source,
            &keys,
            TableSubset::SourceOnly,
            &token
        )
        .unwrap()
        .rows(),
        0
    );
    token.cancel();
    assert!(select_rows(
        rt.handle(),
        &source,
        &target,
        &keys,
        TableSubset::SourceOnly,
        &token
    )
    .is_err());
}
