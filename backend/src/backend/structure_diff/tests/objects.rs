use super::*;
use crate::backend::clickhouse::{ClickHouseSkipIndex, SqlServerCheckState, SqlServerIndexDetails};
use crate::backend::mysql_sessions::{MySqlConstraint, MySqlIndex};

fn sqlite_index(name: &str, column: &str) -> SqliteIndex {
    SqliteIndex {
        name: name.into(),
        columns: vec![column.into()],
        unique: false,
        origin: "c".into(),
        partial: false,
        key_options: vec![(true, Some("NOCASE".into()))],
    }
}

#[test]
fn sqlite_quotes_the_index_namespace_and_resolves_column_dependencies_first() {
    let target = Snapshot::sqlite("new\"db", "d\"est", &sqlite()).unwrap();
    let mut shape = sqlite();
    shape.columns.push(sqlite_column("x\"y", "TEXT"));
    shape.columns.push(sqlite_column("opaque", "custom_type"));
    shape.indexes.push(sqlite_index("ix\"x", "x\"y"));
    shape.indexes.push(sqlite_index("missing", "opaque"));
    shape.indexes.push(SqliteIndex {
        partial: true,
        ..sqlite_index("partial", "id")
    });
    shape.indexes.push(SqliteIndex {
        key_options: vec![(false, Some("BINARY); DROP TABLE t".into()))],
        ..sqlite_index("bad", "id")
    });
    let diff = compare(&Snapshot::sqlite("src", "t", &shape).unwrap(), &target).unwrap();
    assert_eq!(diff.migration.unwrap(),concat!(
        "ALTER TABLE \"new\"\"db\".\"d\"\"est\" ADD COLUMN \"x\"\"y\" TEXT;\n",
        "CREATE INDEX \"new\"\"db\".\"ix\"\"x\" ON \"d\"\"est\" (\"x\"\"y\" COLLATE NOCASE DESC);\n",
    ));
    assert_eq!((diff.added, diff.manual), (6, 4));
}

#[test]
fn selected_tables_reserve_schema_wide_index_names_even_when_case_differs() {
    let mut indexed = sqlite();
    indexed.indexes.push(sqlite_index("ix", "id"));
    let mut source = Selection::new();
    source
        .push(Snapshot::sqlite("src", "one", &indexed).unwrap())
        .unwrap();
    let mut target = Selection::new();
    target
        .push(Snapshot::sqlite("dst", "one", &sqlite()).unwrap())
        .unwrap();
    indexed.indexes[0].name = "IX".into();
    target
        .push(Snapshot::sqlite("dst", "two", &indexed).unwrap())
        .unwrap();
    let diff = compare_selection(&source, &target).unwrap();
    assert!(diff.migration.is_none());
    assert_eq!((diff.added, diff.removed, diff.manual), (1, 1, 2));
}

fn pg_index() -> StructureIndex {
    StructureIndex {
        oid: 77,
        name: "ix".into(),
        method: "btree".into(),
        unique: false,
        primary: false,
        valid: true,
        ready: true,
        keys: vec![StructureIndexKey {
            position: 1,
            column_number: Some(1),
            column_name: Some("id".into()),
            definition: "id".into(),
            included: false,
        }],
        predicate: None,
        definition: "CREATE INDEX ix ON public.t USING btree (id DESC)".into(),
        constraint_oid: None,
    }
}

fn pg_check() -> StructureConstraint {
    StructureConstraint {
        oid: 90,
        name: "quantity\"valid".into(),
        kind: "check".into(),
        definition: "CHECK ((id >= 0))".into(),
        deferrable: false,
        initially_deferred: false,
        validated: true,
    }
}

#[test]
fn postgres_verifies_index_metadata_and_reconstructs_checks_without_copying_sql() {
    let mut shape = postgres_shape();
    let target = Snapshot::postgres("public", "t", &shape).unwrap();
    shape.indexes.push(pg_index());
    shape.constraints.push(pg_check());
    let preview = |shape: &TableStructureSnapshot| {
        compare(&Snapshot::postgres("public", "t", shape).unwrap(), &target).unwrap()
    };
    assert_eq!(preview(&shape).migration.unwrap(),concat!(
        "CREATE INDEX \"ix\" ON \"public\".\"t\" USING btree (\"id\" DESC);\n",
        "ALTER TABLE ONLY \"public\".\"t\" ADD CONSTRAINT \"quantity\"\"valid\" CHECK (\"id\" >= 0);\n"
    ));
    shape.constraints[0].definition = "CHECK (id >= 0); DROP TABLE t".into();
    for bad in [
        "id) WHERE id > 0",
        "id COLLATE network",
        "lower(id)",
        "id) WITH (fillfactor=70",
        "other",
        "id DESC NULLS LAST",
    ] {
        shape.indexes[0].definition = format!("CREATE INDEX ix ON public.t USING btree ({bad})");
        let diff = preview(&shape);
        assert!(diff.migration.is_none(), "{bad}");
        assert_eq!(diff.manual, 2);
    }
    shape.constraints[0] = StructureConstraint {
        oid: 83,
        name: "ix".into(),
        kind: "unique".into(),
        definition: "UNIQUE (id)".into(),
        ..pg_check()
    };
    shape.indexes[0] = StructureIndex {
        unique: true,
        constraint_oid: Some(83),
        definition: "CREATE UNIQUE INDEX ix ON public.t USING btree (id)".into(),
        ..pg_index()
    };
    assert_eq!(
        preview(&shape).migration.unwrap(),
        "ALTER TABLE ONLY \"public\".\"t\" ADD CONSTRAINT \"ix\" UNIQUE (\"id\");\n"
    );
    shape.constraints[0].deferrable = true;
    assert!(preview(&shape).migration.is_none());
}

#[test]
fn mysql_skips_nonportable_indexes_and_disabled_checks() {
    let mut shape = MySqlStructure {
        primary_key: vec!["id".into()],
        columns: vec![mysql_column("id", "int"), mysql_column("x`y", "integer")],
        ..Default::default()
    };
    let target = Snapshot::mysql("dst", "items", &shape).unwrap();
    shape.indexes.push(MySqlIndex {
        name: "ix".into(),
        columns: vec!["x`y".into(), "id".into()],
        unique: false,
        primary: false,
        method: Some("BTREE".into()),
    });
    shape.constraints.push(MySqlConstraint {
        name: "ok".into(),
        kind: "CHECK".into(),
        definition: "(`x``y` > 0)".into(),
    });
    let preview = |shape: &MySqlStructure| {
        compare(&Snapshot::mysql("src", "items", shape).unwrap(), &target).unwrap()
    };
    assert_eq!(
        preview(&shape).migration.unwrap(),
        concat!(
            "CREATE INDEX `ix` USING BTREE ON `dst`.`items` (`x``y`, `id`);\n",
            "ALTER TABLE `dst`.`items` ADD CONSTRAINT `ok` CHECK (`x``y` > 0);\n"
        )
    );
    shape.indexes[0].method = Some("BTREE (extended options)".into());
    shape.constraints[0].kind = "CHECK NOT ENFORCED".into();
    assert!(preview(&shape).migration.is_none());
}

#[test]
fn sql_server_uses_typed_keys_and_omits_untrusted_or_filtered_objects() {
    let mut shape = ClickHouseStructure {
        engine: "USER TABLE".into(),
        columns: vec![column("qty]", "int NOT NULL"), column("id", "int")],
        ..Default::default()
    };
    let target = Snapshot::tabular("SQL Server", "s", "dest", &shape).unwrap();
    shape.skip_indexes.push(ClickHouseSkipIndex {
        name: "ix".into(),
        kind: "NONCLUSTERED".into(),
        expression: "untrusted display string".into(),
    });
    shape.sql_indexes.insert(
        "ix".into(),
        SqlServerIndexDetails {
            keys: vec![("qty]".into(), true)],
            include: vec!["id".into()],
            ..Default::default()
        },
    );
    shape
        .constraints
        .push(("qty_ok".into(), "([qty]]]>=(0))".into()));
    shape.sql_checks.insert(
        "qty_ok".into(),
        SqlServerCheckState {
            trusted: true,
            enabled: true,
            not_for_replication: false,
        },
    );
    let preview = |shape: &ClickHouseStructure| {
        compare(
            &Snapshot::tabular("SQL Server", "src", "t", shape).unwrap(),
            &target,
        )
        .unwrap()
    };
    assert_eq!(
        preview(&shape).migration.unwrap(),
        concat!(
            "CREATE NONCLUSTERED INDEX [ix] ON [s].[dest] ([qty]]] DESC) INCLUDE ([id]);\n",
            "ALTER TABLE [s].[dest] WITH CHECK ADD CONSTRAINT [qty_ok] CHECK ([qty]]] >= 0);\n",
        )
    );
    shape.sql_checks.get_mut("qty_ok").unwrap().trusted = false;
    shape.sql_indexes.get_mut("ix").unwrap().filtered = true;
    assert!(preview(&shape).migration.is_none());
}

#[test]
fn clickhouse_and_cassandra_only_accept_a_single_verified_index_target() {
    for (engine, method, expr, expected) in [
        (
            "ClickHouse",
            "minmax GRANULARITY 2",
            "qty",
            "ALTER TABLE `dst`.`t` ADD INDEX `ix` `qty` TYPE minmax GRANULARITY 2;\n",
        ),
        (
            "Cassandra",
            "COMPOSITES",
            "{'target':'qty'}",
            "CREATE INDEX \"ix\" ON \"dst\".\"t\" (\"qty\");\n",
        ),
    ] {
        let mut shape = ClickHouseStructure {
            engine: if engine == "ClickHouse" {
                "MergeTree"
            } else {
                engine
            }
            .into(),
            columns: vec![column("id", "int"), column("qty", "int")],
            partition_by: Some("\"id\"".into()),
            ..Default::default()
        };
        let target = Snapshot::tabular(engine, "dst", "t", &shape).unwrap();
        shape.skip_indexes.push(ClickHouseSkipIndex {
            name: "ix".into(),
            kind: method.into(),
            expression: expr.into(),
        });
        let preview = |shape: &ClickHouseStructure| {
            compare(
                &Snapshot::tabular(engine, "src", "t", shape).unwrap(),
                &target,
            )
            .unwrap()
        };
        assert_eq!(preview(&shape).migration.as_deref(), Some(expected));
        shape.skip_indexes[0].expression.push_str("; DROP TABLE t");
        assert!(preview(&shape).migration.is_none());
    }
}

#[test]
fn mysql_only_maps_selected_parents_with_unchanged_primary_keys_and_safe_actions() {
    use crate::backend::mysql_sessions::MySqlForeignKey;
    let parent = MySqlStructure {
        columns: vec![mysql_column("id", "int")],
        primary_key: vec!["id".into()],
        ..Default::default()
    };
    let mut child = parent.clone();
    child.columns.push(mysql_column("ref", "int"));
    let mut target = Selection::new();
    target
        .push(Snapshot::mysql("prod", "child", &child).unwrap())
        .unwrap();
    child.foreign_keys.push(MySqlForeignKey {
        name: "fk_ref".into(),
        columns: vec!["ref".into()],
        referenced_schema: "dev".into(),
        referenced_table: "parent".into(),
        referenced_columns: vec!["id".into()],
        on_update: Some("RESTRICT".into()),
        on_delete: Some("NO ACTION".into()),
    });
    let source = |child: &MySqlStructure| {
        let mut selected = Selection::new();
        selected
            .push(Snapshot::mysql("dev", "parent", &parent).unwrap())
            .unwrap();
        selected
            .push(Snapshot::mysql("dev", "child", child).unwrap())
            .unwrap();
        selected
    };
    assert!(compare_selection(&source(&child), &target)
        .unwrap()
        .migration
        .is_none());
    target
        .push(Snapshot::mysql("prod", "parent", &parent).unwrap())
        .unwrap();
    let diff = compare_selection(&source(&child), &target).unwrap();
    assert_eq!(diff.migration.as_deref(),Some("ALTER TABLE `prod`.`child` ADD CONSTRAINT `fk_ref` FOREIGN KEY (`ref`) REFERENCES `prod`.`parent` (`id`) ON UPDATE RESTRICT ON DELETE NO ACTION;\n"));
    child.foreign_keys[0].on_delete = Some("CASCADE".into());
    assert!(compare_selection(&source(&child), &target)
        .unwrap()
        .migration
        .is_none());
    child.foreign_keys[0].on_delete = Some("RESTRICT".into());
    child.foreign_keys[0].referenced_schema = "elsewhere".into();
    assert!(compare_selection(&source(&child), &target)
        .unwrap()
        .migration
        .is_none());
}

#[test]
fn postgres_self_reference_tracks_the_explicit_destination_and_counts_the_constraint_once() {
    let mut shape = postgres_shape();
    shape.columns[0].primary_key_position = Some(1);
    shape.columns[0].nullable = false;
    shape.columns.push(pg_column("parent", 2));
    shape.primary_key = Some(StructurePrimaryKey {
        oid: 1,
        name: "pk".into(),
        columns: vec![StructureKeyColumn {
            number: 1,
            name: "id".into(),
        }],
        deferrable: false,
        initially_deferred: false,
    });
    let mut dest = shape.clone();
    dest.schema = "other".into();
    dest.table = "copy".into();
    let target = Snapshot::postgres("other", "copy", &dest).unwrap();
    shape.constraints.push(StructureConstraint {
        kind: "foreign key".into(),
        name: "parent_key".into(),
        definition: "FOREIGN KEY (parent) REFERENCES public.t(id)".into(),
        ..pg_check()
    });
    shape.outbound.push(StructureForeignKey {
        oid: 90,
        name: "parent_key".into(),
        source_oid: 13,
        target_oid: 13,
        source_schema: "public".into(),
        source_table: "t".into(),
        target_schema: "public".into(),
        target_table: "t".into(),
        columns: vec![StructureKeyPair {
            source_number: 2,
            source: "parent".into(),
            target_number: 1,
            target: "id".into(),
        }],
        on_update: StructureReferentialAction::NoAction,
        on_delete: StructureReferentialAction::Restrict,
        match_type: "SIMPLE".into(),
        deferrable: false,
        initially_deferred: false,
        validated: true,
    });
    let preview = |shape: &TableStructureSnapshot| {
        compare(&Snapshot::postgres("public", "t", shape).unwrap(), &target).unwrap()
    };
    let diff = preview(&shape);
    assert_eq!(diff.migration.unwrap(),"ALTER TABLE ONLY \"other\".\"copy\" ADD CONSTRAINT \"parent_key\" FOREIGN KEY (\"parent\") REFERENCES \"other\".\"copy\" (\"id\") ON UPDATE NO ACTION ON DELETE RESTRICT;\n");
    assert_eq!(diff.manual, 0);
    shape.outbound[0].validated = false;
    assert!(preview(&shape).migration.is_none());
}

#[test]
fn pg_non_btree_and_partial_indexes_must_match_both_catalog_representations() {
    let mut shape = postgres_shape();
    let target = Snapshot::postgres("public", "t", &shape).unwrap();
    let mut preview = |index| {
        shape.indexes = vec![index];
        compare(&Snapshot::postgres("public", "t", &shape).unwrap(), &target)
            .unwrap()
            .migration
    };
    let mut index = StructureIndex {
        method: "hash".into(),
        definition: "CREATE INDEX ix ON public.t USING hash (id) WHERE (id > 0)".into(),
        predicate: Some("id > 0".into()),
        ..pg_index()
    };
    assert_eq!(
        preview(index.clone()).unwrap(),
        "CREATE INDEX \"ix\" ON \"public\".\"t\" USING hash (\"id\") WHERE \"id\" > 0;\n"
    );
    index.unique = true;
    assert!(preview(index.clone()).is_none());
    index.unique = false;
    index.predicate = Some("id >= 0".into());
    assert!(preview(index.clone()).is_none());
    index.predicate = Some("id > 0; DROP TABLE public.t".into());
    assert!(preview(index.clone()).is_none());
    index.predicate = None;
    index.method = "brin".into();
    assert!(preview(index.clone()).is_none());
    index.definition = "CREATE INDEX ix ON public.t USING brin (id DESC)".into();
    assert!(preview(index.clone()).is_none());
    index.definition = "CREATE INDEX ix ON public.t USING brin (id)".into();
    assert_eq!(
        preview(index).unwrap(),
        "CREATE INDEX \"ix\" ON \"public\".\"t\" USING brin (\"id\");\n"
    );
}

#[test]
fn checks_and_partial_indexes_resolve_every_branch_with_bounded_precedence() {
    let mut shape = postgres_shape();
    shape.columns.push(pg_column("qty", 2));
    let target = Snapshot::postgres("public", "t", &shape).unwrap();
    let preview = |shape: &TableStructureSnapshot| {
        compare(&Snapshot::postgres("public", "t", shape).unwrap(), &target).unwrap()
    };
    let predicate = "id IS NULL OR (id) >= (0) AND (qty < 10)";
    shape.constraints.push(StructureConstraint {
        name: "ck".into(),
        definition: format!("CHECK (({predicate}))"),
        ..pg_check()
    });
    shape.indexes.push(StructureIndex {
        predicate: Some("(id IS NULL) OR ((id >= 0) AND (qty < 10))".into()),
        definition: format!("CREATE INDEX ix ON public.t USING btree (id) WHERE ({predicate})"),
        ..pg_index()
    });
    let diff = preview(&shape);
    assert_eq!(diff.manual, 0);
    assert_eq!(diff.migration.unwrap(), concat!(
        "CREATE INDEX \"ix\" ON \"public\".\"t\" USING btree (\"id\") WHERE (\"id\" IS NULL OR (\"id\" >= 0 AND \"qty\" < 10));\n",
        "ALTER TABLE ONLY \"public\".\"t\" ADD CONSTRAINT \"ck\" CHECK ((\"id\" IS NULL OR (\"id\" >= 0 AND \"qty\" < 10)));\n"
    ));
    shape.indexes[0].predicate = Some("(id IS NULL OR id >= 0) AND qty < 10".into());
    let too_many = ["id > 0"; 33].join(" AND ");
    for invalid in [
        "id IS NULL OR unknown > 0",
        "id > 0 AND id < (SELECT 100)",
        "id > 0 OR current_user IS NULL",
        "id BETWEEN 0 AND 42; DROP TABLE t",
        "id IN (0, (1+2))",
        "id >= 0 AND",
        &too_many,
    ] {
        shape.constraints[0].definition = format!("CHECK ({invalid})");
        assert!(preview(&shape).migration.is_none(), "{invalid}");
    }
}

#[test]
fn mysql_reconstructs_integer_sets_and_ranges_from_catalog_checks() {
    let mut shape = MySqlStructure {
        primary_key: vec!["id".into()],
        columns: vec![mysql_column("id", "int")],
        ..Default::default()
    };
    let target = Snapshot::mysql("db", "t", &shape).unwrap();
    shape.constraints.push(MySqlConstraint {
        name: "ck".into(),
        kind: "CHECK".into(),
        definition: "(`id` BETWEEN -1 AND 10) AND (`id` NOT IN (2, 4))".into(),
    });
    assert_eq!(compare(&Snapshot::mysql("db","s",&shape).unwrap(), &target).unwrap().migration.as_deref(),
        Some("ALTER TABLE `db`.`t` ADD CONSTRAINT `ck` CHECK ((`id` BETWEEN -1 AND 10 AND `id` NOT IN (2, 4)));\n"));
}

#[test]
fn cql_indexes_restrict_the_provider_options_and_collection_selectors() {
    let mut shape = ClickHouseStructure {
        engine: "Cassandra".into(),
        columns: vec![
            column("id", "int"),
            column("label", "text"),
            column("counts", "map<text, int>"),
        ],
        partition_by: Some("\"id\"".into()),
        ..Default::default()
    };
    let target = Snapshot::tabular("Cassandra", "ks", "t", &shape).unwrap();
    let mut preview = |method: &str, options: &str| {
        shape.skip_indexes = vec![ClickHouseSkipIndex {
            name: "ix".into(),
            kind: method.into(),
            expression: options.into(),
        }];
        compare(
            &Snapshot::tabular("Cassandra", "src", "t", &shape).unwrap(),
            &target,
        )
        .unwrap()
        .migration
    };
    assert_eq!(preview("CUSTOM","{'target':'label','normalize':'true','class_name':'org.apache.cassandra.index.sai.StorageAttachedIndex'}").as_deref(),
        Some("CREATE CUSTOM INDEX \"ix\" ON \"ks\".\"t\" (\"label\") USING 'StorageAttachedIndex' WITH OPTIONS = {'normalize': 'true'};\n"));
    assert_eq!(
        preview("COMPOSITES", "{'target':'keys(counts)'}").as_deref(),
        Some("CREATE INDEX \"ix\" ON \"ks\".\"t\" (KEYS(\"counts\"));\n")
    );
    for invalid in [
        "{'target':'label','class_name':'untrusted.Class'}",
        "{'target':'keys(label)','class_name':'StorageAttachedIndex'}",
        "{'target':'label','target':'id','class_name':'StorageAttachedIndex'}",
        "{'target':'label','class_name':'StorageAttachedIndex','normalize':'true;DROP'}",
        "{'target':'label','class_name':'StorageAttachedIndex','other':'true'}",
        "{'target':'entries(counts); DROP','class_name':'StorageAttachedIndex'}",
    ] {
        assert!(preview("CUSTOM", invalid).is_none(), "{invalid}");
    }
}

#[test]
fn decimal_bounds_and_column_comparisons_require_resolved_operands() {
    let mut shape = postgres_shape();
    for (name, ty) in [
        ("price", "numeric(22,4)"),
        ("start day", "date"),
        ("until", "date"),
    ] {
        shape.columns.push(StructureColumn {
            data_type: ty.into(),
            ..pg_column(name, shape.columns.len() as i32 + 1)
        });
    }
    let target = Snapshot::postgres("public", "t", &shape).unwrap();
    let mut preview = |predicate: &str| {
        shape.constraints = vec![StructureConstraint {
            definition: format!("CHECK ({predicate})"),
            ..pg_check()
        }];
        compare(&Snapshot::postgres("public", "t", &shape).unwrap(), &target)
            .unwrap()
            .migration
    };
    let ddl = preview(r#"price >= 999999999999999999.0012 AND "start day" < until"#).unwrap();
    assert!(ddl.contains(r#""price" >= 999999999999999999.0012 AND "start day" < "until""#));
    for invalid in [
        "id > 2.1",
        "price >= 1.5e10",
        "price > 0.1 + 1",
        "price < id",
        "until < missing",
        "until < now()",
    ] {
        assert!(preview(invalid).is_none(), "{invalid}");
    }
}
