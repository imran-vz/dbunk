//! Choices are translated to the same typed input the fixture probes exercise.
use Dialect::*;
use dbunk_lib::backend::structure_diff::{
    Dialect,
    create::{Column, Initial, Key},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DefaultKind {
    None,
    Identity,
    Number,
    Text,
    Now,
}
impl DefaultKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Identity => "Identity",
            Self::Number => "Number",
            Self::Text => "Text",
            Self::Now => "Current time",
        }
    }
    pub fn takes_input(self) -> bool {
        matches!(self, Self::Text | Self::Number)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub key: Key,
    pub nullable: bool,
    pub initial: DefaultKind,
}

pub(super) fn key_label(key: Key) -> &'static str {
    match key {
        Key::None => "None",
        Key::Primary => "PK",
        Key::Partition => "Partition",
        Key::Clustering => "Clustering",
        Key::Sorting => "Sort",
        Key::Static => "Static",
    }
}

pub(super) fn namespace_label(db: Dialect) -> &'static str {
    match db {
        Cassandra => "Keyspace",
        Postgres | SqlServer => "Schema",
        Sqlite | Mysql | ClickHouse => "Database",
    }
}

pub(super) fn seed(db: Dialect, first: bool) -> (&'static str, Options) {
    let (ty, key) = match db {
        Postgres => ("bigint", Key::Primary),
        Mysql => ("bigint", Key::Primary),
        SqlServer => ("bigint", Key::Primary),
        Sqlite => ("INTEGER", Key::Primary),
        Cassandra => ("uuid", Key::Partition),
        ClickHouse => ("UInt64", Key::Sorting),
    };
    let text = match db {
        SqlServer => "nvarchar(255)",
        Mysql => "varchar(255)",
        ClickHouse => "String",
        Sqlite => "TEXT",
        _ => "text",
    };
    if first {
        (
            ty,
            Options {
                key,
                nullable: false,
                initial: DefaultKind::None,
            },
        )
    } else {
        (
            text,
            Options {
                key: Key::None,
                nullable: true,
                initial: DefaultKind::None,
            },
        )
    }
}
impl Options {
    pub fn allows_null_toggle(self, db: Dialect) -> bool {
        db != Cassandra && self.key == Key::None
    }
    pub fn cycle_key(&mut self, db: Dialect) {
        self.key = match (db, self.key) {
            (Cassandra | ClickHouse, Key::None) => Key::Partition,
            (ClickHouse, Key::Partition) => Key::Sorting,
            (Cassandra, Key::Partition) => Key::Clustering,
            (Cassandra, Key::Clustering) => Key::Static,
            (_, Key::None) => Key::Primary,
            _ => Key::None,
        };
        if self.key != Key::Primary && self.initial == DefaultKind::Identity {
            self.initial = DefaultKind::None;
        }
        if !self.allows_null_toggle(db) {
            self.nullable = matches!(self.key, Key::None | Key::Static);
        }
    }

    pub fn cycle_default(&mut self, db: Dialect) {
        use DefaultKind::*;
        self.initial = match (db, self.initial) {
            (Cassandra, _) => None,
            (_, None) if self.key == Key::Primary => Identity,
            (_, None | Identity) => Number,
            (_, Number) => Text,
            (_, Text) => Now,
            (_, Now) => None,
        };
    }
    pub fn column(self, name: String, data_type: String, default: String) -> Column {
        let initial = match self.initial {
            DefaultKind::None => None,
            DefaultKind::Identity => Some(Initial::Identity),
            DefaultKind::Number => Some(Initial::Number(default.trim().to_owned())),
            DefaultKind::Text => Some(Initial::Text(default)),
            DefaultKind::Now => Some(Initial::CurrentTimestamp),
        };
        Column {
            name,
            data_type,
            key: self.key,
            nullable: self.nullable,
            initial,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbunk_lib::backend::structure_diff::create::Table;

    #[test]
    fn each_grid_starts_with_a_valid_key_and_an_optional_text_column() {
        for db in [Postgres, Mysql, Sqlite, SqlServer, Cassandra, ClickHouse] {
            let (ty, id) = seed(db, true);
            let (text, label) = seed(db, false);
            let table = Table {
                dialect: db,
                namespace: "app".into(),
                name: "orders".into(),
                columns: vec![
                    id.column("id".into(), ty.into(), String::new()),
                    label.column("label".into(), text.into(), String::new()),
                ],
            };
            let sql = table.statement().unwrap();
            assert!(sql.starts_with("CREATE TABLE "));
            assert!(!id.allows_null_toggle(db));
            assert_eq!(label.allows_null_toggle(db), db != Cassandra);
        }
    }

    #[test]
    fn key_changes_do_not_keep_an_impossible_identity_or_nullability() {
        let (_, mut id) = seed(Postgres, true);
        id.cycle_default(Postgres);
        assert_eq!(id.initial, DefaultKind::Identity);
        id.cycle_key(Postgres);
        assert_eq!(id.initial, DefaultKind::None);
        id.nullable = true;
        id.cycle_key(Postgres);
        assert!(!id.nullable);
        let (_, mut field) = seed(Cassandra, false);
        for key in [Key::Partition, Key::Clustering, Key::Static, Key::None] {
            field.cycle_key(Cassandra);
            assert_eq!(field.key, key);
            assert_eq!(field.nullable, matches!(key, Key::Static | Key::None));
        }
    }

    #[test]
    fn default_kind_distinguishes_an_empty_string_from_no_default() {
        let (_, mut field) = seed(Sqlite, false);
        field.cycle_default(Sqlite);
        field.cycle_default(Sqlite);
        let value = field.column("note".into(), "TEXT".into(), String::new());
        assert!(matches!(value.initial,Some(Initial::Text(s)) if s.is_empty()));
        field.cycle_default(Sqlite);
        field.cycle_default(Sqlite);
        assert!(
            field
                .column("note".into(), "TEXT".into(), "hidden".into())
                .initial
                .is_none()
        );
    }
}
