//! Select from the read-only table-valued form of SQLite PRAGMAs. These
//! tools never change journal mode, run a checkpoint or load an extension.
use super::Tool;

pub(super) const TOOLS: &[Tool] = &[
    ("Session", "SELECT sqlite_version() AS sqlite_version, journal_mode, synchronous,
       foreign_keys, cache_size, query_only
FROM pragma_journal_mode(), pragma_synchronous(), pragma_foreign_keys(),
     pragma_cache_size(), pragma_query_only() LIMIT 1"),
    ("Databases", "SELECT seq, name, CASE WHEN file = '' THEN 'memory or temporary' ELSE 'file' END AS storage
FROM pragma_database_list() ORDER BY seq LIMIT 100"),
    ("Main database space", "SELECT page_size, page_count, freelist_count, page_size * page_count AS database_bytes,
       page_size * freelist_count AS reusable_bytes
FROM pragma_page_size(), pragma_page_count(), pragma_freelist_count() LIMIT 1"),
    ("B-tree pages", "SELECT name, pageno, pagetype, ncell, payload, unused, mx_payload, pgsize
FROM dbstat('main') LIMIT 1000"),
    ("Tables", "SELECT schema, name, type, ncol AS column_count,
       wr AS without_rowid, strict
FROM pragma_table_list()
WHERE type IN ('table', 'virtual', 'view')
ORDER BY schema, name LIMIT 1000"),
    ("Columns", r#"SELECT t.schema, t.name AS table_name, c.cid, c.name AS column_name,
       c.type, c."notnull" AS not_null, c.pk AS primary_key_position, c.hidden
FROM pragma_table_list() AS t
CROSS JOIN pragma_table_xinfo(t.name, t.schema) AS c
WHERE t.type = 'table' ORDER BY t.schema, t.name, c.cid LIMIT 2000"#),
    ("Indexes", r#"SELECT t.schema, t.name AS table_name, i.name AS index_name,
       i."unique" AS is_unique, i.origin, i.partial, c.seqno, c.name AS column_name, c.coll
FROM pragma_table_list() AS t
CROSS JOIN pragma_index_list(t.name, t.schema) AS i
CROSS JOIN pragma_index_xinfo(i.name, t.schema) AS c
WHERE t.type = 'table' AND c."key" = 1
ORDER BY t.schema, t.name, i.name, c.seqno LIMIT 2000"#),
    ("Foreign keys", r#"SELECT t.schema, t.name AS table_name, f.id, f.seq, f."from" AS source_column,
       f."table" AS target_table, f."to" AS target_column, f.on_update, f.on_delete
FROM pragma_table_list() AS t
CROSS JOIN pragma_foreign_key_list(t.name, t.schema) AS f
WHERE t.type = 'table' ORDER BY t.schema, t.name, f.id, f.seq LIMIT 2000"#),
    ("Main triggers", "SELECT name, tbl_name AS table_name
FROM main.sqlite_schema WHERE type = 'trigger' ORDER BY tbl_name, name LIMIT 1000"),
    ("Functions", "SELECT name, builtin, type, enc, narg, flags
FROM pragma_function_list() ORDER BY name, narg LIMIT 1000"),
    ("Collations", "SELECT seq, name FROM pragma_collation_list() ORDER BY seq LIMIT 500"),
    ("Virtual table modules", "SELECT name FROM pragma_module_list() ORDER BY name LIMIT 500"),
    ("Compile options", "SELECT compile_options FROM pragma_compile_options() ORDER BY compile_options LIMIT 500"),
];
