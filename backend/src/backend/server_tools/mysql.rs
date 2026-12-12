//! MySQL 8.4 and MariaDB 11.4 share these INFORMATION_SCHEMA columns.
//! Scoped to the current database or rows visible to the signed-in user.
//! No reliance on PROCESS or unrestricted performance_schema privileges.
use super::Tool;

pub(super) const TOOLS: &[Tool] = &[
    (
        "Session",
        "SELECT VERSION() AS server_version, CONNECTION_ID() AS connection_id,
       CURRENT_USER() AS account_name, DATABASE() AS database_name,
       @@session.autocommit AS autocommit, @@global.read_only AS server_read_only,
       @@session.time_zone AS session_time_zone, @@session.sql_mode AS sql_mode,
       @@session.character_set_connection AS connection_charset,
       @@session.collation_connection AS connection_collation
LIMIT 1",
    ),
    (
        "Processes",
        "SELECT ID, USER, HOST, DB, COMMAND, TIME AS seconds_in_state, STATE
FROM information_schema.PROCESSLIST
ORDER BY TIME DESC, ID LIMIT 500",
    ),
    (
        "Databases",
        "SELECT SCHEMA_NAME, DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME
FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME LIMIT 1000",
    ),
    (
        "Table space",
        "SELECT TABLE_NAME, ENGINE, ROW_FORMAT, TABLE_ROWS AS estimated_rows,
       DATA_LENGTH AS data_bytes, INDEX_LENGTH AS index_bytes,
       DATA_FREE AS free_bytes, AUTO_INCREMENT, TABLE_COLLATION
FROM information_schema.TABLES
WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'
ORDER BY DATA_LENGTH + INDEX_LENGTH DESC, TABLE_NAME LIMIT 1000",
    ),
    (
        "Partitions",
        "SELECT TABLE_NAME, PARTITION_NAME, SUBPARTITION_NAME,
       PARTITION_METHOD, PARTITION_ORDINAL_POSITION, TABLE_ROWS AS estimated_rows,
       DATA_LENGTH AS data_bytes, INDEX_LENGTH AS index_bytes
FROM information_schema.PARTITIONS
WHERE TABLE_SCHEMA = DATABASE() AND PARTITION_NAME IS NOT NULL
ORDER BY TABLE_NAME, PARTITION_ORDINAL_POSITION, SUBPARTITION_ORDINAL_POSITION LIMIT 2000",
    ),
    (
        "Indexes",
        "SELECT TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX, COLUMN_NAME, INDEX_TYPE,
       NON_UNIQUE, CARDINALITY, SUB_PART, COLLATION
FROM information_schema.STATISTICS
WHERE TABLE_SCHEMA = DATABASE()
ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX LIMIT 2000",
    ),
    (
        "Foreign keys",
        "SELECT k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA,
       k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE
FROM information_schema.KEY_COLUMN_USAGE AS k
JOIN information_schema.REFERENTIAL_CONSTRAINTS AS r
    ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.TABLE_NAME = k.TABLE_NAME
   AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME
WHERE k.TABLE_SCHEMA = DATABASE() AND k.REFERENCED_TABLE_NAME IS NOT NULL
ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION LIMIT 2000",
    ),
    (
        "Views",
        "SELECT TABLE_NAME, IS_UPDATABLE, CHECK_OPTION, SECURITY_TYPE, COLLATION_CONNECTION
FROM information_schema.VIEWS
WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME LIMIT 1000",
    ),
    (
        "Triggers",
        "SELECT TRIGGER_NAME, EVENT_OBJECT_TABLE, EVENT_MANIPULATION,
       ACTION_TIMING, ACTION_ORIENTATION, CREATED
FROM information_schema.TRIGGERS
WHERE TRIGGER_SCHEMA = DATABASE() ORDER BY EVENT_OBJECT_TABLE, TRIGGER_NAME LIMIT 1000",
    ),
    (
        "Routines",
        "SELECT ROUTINE_NAME, ROUTINE_TYPE, DATA_TYPE, IS_DETERMINISTIC,
       SQL_DATA_ACCESS, SECURITY_TYPE, CREATED, LAST_ALTERED
FROM information_schema.ROUTINES
WHERE ROUTINE_SCHEMA = DATABASE() ORDER BY ROUTINE_NAME LIMIT 1000",
    ),
    (
        "Scheduled events",
        "SELECT EVENT_NAME, EVENT_TYPE, STATUS, EXECUTE_AT, INTERVAL_VALUE,
       INTERVAL_FIELD, STARTS, ENDS, LAST_EXECUTED
FROM information_schema.EVENTS
WHERE EVENT_SCHEMA = DATABASE() ORDER BY EVENT_NAME LIMIT 1000",
    ),
    (
        "Schema grants",
        "SELECT GRANTEE, TABLE_SCHEMA, PRIVILEGE_TYPE, IS_GRANTABLE
FROM information_schema.SCHEMA_PRIVILEGES
WHERE TABLE_SCHEMA = DATABASE() ORDER BY GRANTEE, PRIVILEGE_TYPE LIMIT 1000",
    ),
    (
        "Storage engines",
        "SELECT ENGINE, SUPPORT, TRANSACTIONS, XA, SAVEPOINTS
FROM information_schema.ENGINES ORDER BY ENGINE LIMIT 100",
    ),
];
