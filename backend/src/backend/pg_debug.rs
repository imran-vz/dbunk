//! PL/pgSQL debugger commands for a single dedicated, autocommit query tab.
//! The extension owns the target and frame selection. Store its handle on
//! the PostgreSQL backend so reconnects cannot replay stale session IDs.
//! Only exact templates may resolve extension identifiers. Never search the
//! caller's search_path, accept an arbitrary schema, or interpolate inputs.
use crate::postgres::sql_params::{scan_parameters, ExecutionPlan, ExecutionShape};

const MISSING: &str =
    "Install pldbgapi and grant access to its debugger functions in this database";
const CHANGED: &str = "Debugger session or extension changed. Listen for the routine again";

// Match the extension's C entry points and their exact int4 / oid signatures.
// Including every function OID binds all subsequent steps to the same API.
// Limit the result to one extension with its complete set of entry points.
const API: &str = "
SELECT n.nspname::pg_catalog.text AS schema_name,
       pg_catalog.format('%s:%s:%s:%s', pg_catalog.pg_backend_pid(), e.oid, n.oid,
         pg_catalog.string_agg(p.oid::pg_catalog.text, ',' ORDER BY p.oid)) AS binding,
       pg_catalog.current_setting('dbunk.debug_binding', true) AS previous,
       pg_catalog.max(t.typrelid) FILTER (WHERE t.typname OPERATOR(pg_catalog.=) 'breakpoint') AS breakpoint_rel,
       pg_catalog.max(t.typrelid) FILTER (WHERE t.typname OPERATOR(pg_catalog.=) 'var') AS var_rel,
       pg_catalog.max(t.typrelid) FILTER (WHERE t.typname OPERATOR(pg_catalog.=) 'frame') AS frame_rel
FROM pg_catalog.pg_extension e
JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) e.extnamespace
JOIN pg_catalog.pg_depend d ON d.refobjid OPERATOR(pg_catalog.=) e.oid
  AND d.refclassid OPERATOR(pg_catalog.=) 'pg_catalog.pg_extension'::pg_catalog.regclass
  AND d.classid OPERATOR(pg_catalog.=) 'pg_catalog.pg_proc'::pg_catalog.regclass
  AND d.deptype OPERATOR(pg_catalog.=) 'e'
JOIN pg_catalog.pg_proc p ON p.oid OPERATOR(pg_catalog.=) d.objid
  AND p.pronamespace OPERATOR(pg_catalog.=) n.oid
JOIN pg_catalog.pg_language lang ON p.prolang OPERATOR(pg_catalog.=) lang.oid
LEFT JOIN pg_catalog.pg_type t ON t.oid OPERATOR(pg_catalog.=) p.prorettype
  AND t.typnamespace OPERATOR(pg_catalog.=) n.oid
  AND t.typtype OPERATOR(pg_catalog.=) 'c'
JOIN (VALUES
  ('pldbg_create_listener',''), ('pldbg_set_global_breakpoint','23 26 23 23'),
  ('pldbg_wait_for_target','23'), ('pldbg_wait_for_breakpoint','23'),
  ('pldbg_step_into','23'), ('pldbg_step_over','23'), ('pldbg_continue','23'),
  ('pldbg_get_stack','23'), ('pldbg_select_frame','23 23'),
  ('pldbg_get_variables','23'), ('pldbg_get_source','23 26'),
  ('pldbg_get_breakpoints','23'), ('pldbg_set_breakpoint','23 26 23'),
  ('pldbg_drop_breakpoint','23 26 23')
) AS expected(name,args) ON p.proname OPERATOR(pg_catalog.=) expected.name::pg_catalog.name
  AND p.proargtypes::pg_catalog.text OPERATOR(pg_catalog.=) expected.args
WHERE e.extname OPERATOR(pg_catalog.=) 'pldbgapi'
  AND lang.lanname OPERATOR(pg_catalog.=) 'c'
  AND pg_catalog.has_schema_privilege(n.oid, 'USAGE')
  AND pg_catalog.has_function_privilege(p.oid, 'EXECUTE')
GROUP BY e.oid,n.oid,n.nspname
HAVING pg_catalog.count(*) OPERATOR(pg_catalog.=) 14";

const SCHEMA: &str = "__dbunk_pldbgapi__";
const CONTEXT: &str = "__dbunk_debugger_context__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebugCommand {
    Targets,
    Listen,
    Wait,
    StepInto,
    StepOver,
    Continue,
    Stack,
    SelectFrame,
    Variables,
    Source,
    Breakpoints,
    Add,
    Remove,
}

const LISTEN: &str = "WITH target AS MATERIALIZED (
    SELECT a.pid, p.oid, ctx.binding
    FROM __dbunk_debugger_context__ ctx
    CROSS JOIN pg_catalog.pg_stat_activity a
    JOIN pg_catalog.pg_proc p ON p.oid OPERATOR(pg_catalog.=) :function_oid::pg_catalog.text::pg_catalog.oid
    JOIN pg_catalog.pg_language l ON p.prolang OPERATOR(pg_catalog.=) l.oid
    WHERE a.pid OPERATOR(pg_catalog.=) :target_pid::pg_catalog.text::pg_catalog.int4
      AND a.pid OPERATOR(pg_catalog.<>) pg_catalog.pg_backend_pid()
      AND a.usename OPERATOR(pg_catalog.=) SESSION_USER
      AND a.datname OPERATOR(pg_catalog.=) pg_catalog.current_database()
      AND a.backend_type OPERATOR(pg_catalog.=) 'client backend' AND l.lanname OPERATOR(pg_catalog.=) 'plpgsql'
), listener AS MATERIALIZED (
    SELECT t.*, __dbunk_pldbgapi__.pldbg_create_listener() AS handle FROM target t
), armed AS MATERIALIZED (
    SELECT l.* FROM listener l
    WHERE __dbunk_pldbgapi__.pldbg_set_global_breakpoint(l.handle, l.oid, '-1'::pg_catalog.int4, l.pid)
)
SELECT pid AS target_pid, oid AS function_oid,
       pg_catalog.set_config('dbunk.debug_session', handle::pg_catalog.text, false) AS debugger_session,
       pg_catalog.set_config('dbunk.debug_binding', binding, false) AS debugger_binding
FROM armed";

macro_rules! call {
    ($name:literal $(,$args:literal)?) => {
        concat!("SELECT f.* FROM __dbunk_debugger_context__ ctx CROSS JOIN LATERAL __dbunk_pldbgapi__.pldbg_", $name, "(ctx.handle", $(", ",$args,)? ") f")
    };
}

impl DebugCommand {
    /// Stable template for named parameter collection, approval and dispatch.
    /// The actor binds the actual extension on its already admitted session.
    pub fn sql(self) -> &'static str {
        match self {
            Self::Targets => "SELECT pg_catalog.pg_backend_pid() AS target_pid, p.oid AS function_oid,
                n.nspname AS schema, p.proname AS routine, pg_catalog.pg_get_function_identity_arguments(p.oid) AS arguments
                FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) p.pronamespace
                JOIN pg_catalog.pg_language l ON l.oid OPERATOR(pg_catalog.=) p.prolang
                WHERE l.lanname OPERATOR(pg_catalog.=) 'plpgsql' AND pg_catalog.has_function_privilege(p.oid, 'EXECUTE')
                ORDER BY n.nspname, p.proname, p.oid",
            Self::Listen => LISTEN,
            // Do not expand a volatile composite expression with (f()).*.
            // PostgreSQL can call it once per output column.
            Self::Wait => "WITH target AS MATERIALIZED (
                SELECT ctx.handle, __dbunk_pldbgapi__.pldbg_wait_for_target(ctx.handle) AS pid
                FROM __dbunk_debugger_context__ ctx)
                SELECT t.pid, bp.* FROM target t CROSS JOIN LATERAL __dbunk_pldbgapi__.pldbg_wait_for_breakpoint(
                   CASE WHEN t.pid IS NOT NULL THEN t.handle END) bp",
            Self::StepInto => call!("step_into"),
            Self::StepOver => call!("step_over"),
            Self::Continue => call!("continue"),
            Self::Stack => call!("get_stack"),
            Self::SelectFrame => call!("select_frame",":frame::pg_catalog.text::pg_catalog.int4"),
            Self::Variables => call!("get_variables"),
            Self::Breakpoints => call!("get_breakpoints"),
            Self::Add => call!("set_breakpoint",":function_oid::pg_catalog.text::pg_catalog.oid, :line::pg_catalog.text::pg_catalog.int4"),
            Self::Remove => call!("drop_breakpoint",":function_oid::pg_catalog.text::pg_catalog.oid, :line::pg_catalog.text::pg_catalog.int4"),
            Self::Source => "SELECT n AS line, source FROM __dbunk_debugger_context__ ctx
                CROSS JOIN LATERAL pg_catalog.unnest(pg_catalog.string_to_array(
                __dbunk_pldbgapi__.pldbg_get_source(ctx.handle, :function_oid::pg_catalog.text::pg_catalog.oid),
                pg_catalog.chr(10))) WITH ORDINALITY AS lines(source, n)",
        }
    }

    pub(crate) fn planned(plan: &ExecutionPlan) -> Option<Self> {
        let sql = plan.policy_sql().trim();
        if !sql.contains(SCHEMA) {
            return None;
        }
        use DebugCommand::*;
        [
            Listen,
            Wait,
            StepInto,
            StepOver,
            Continue,
            Stack,
            SelectFrame,
            Variables,
            Source,
            Breakpoints,
            Add,
            Remove,
        ]
        .into_iter()
        .find(|command| {
            let template = command.sql();
            if command.needs_input() {
                scan_parameters(template).is_ok_and(|scan| scan.rewrite(template).0 == sql)
            } else {
                template == sql
            }
        })
    }

    async fn bind(
        self,
        client: &tokio_postgres::Client,
        template: &str,
    ) -> Result<String, &'static str> {
        if self == Self::Targets {
            return Ok(template.to_owned());
        }
        let row = client.query_one(API, &[]).await.map_err(|_| MISSING)?;
        let schema = row.try_get::<_, &str>(0).map_err(|_| MISSING)?;
        let binding = row.try_get::<_, &str>(1).map_err(|_| MISSING)?;
        let previous = row.try_get::<_, Option<&str>>(2).map_err(|_| MISSING)?;
        self.qualify(template, schema, binding, previous)
    }

    fn qualify(
        self,
        template: &str,
        schema: &str,
        binding: &str,
        previous: Option<&str>,
    ) -> Result<String, &'static str> {
        if schema.is_empty()
            || schema.len() > 256
            || schema.chars().any(char::is_control)
            || binding.is_empty()
            || binding.len() > 256
            || !binding
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b':' | b','))
        {
            return Err(MISSING);
        }
        if self != Self::Listen && previous != Some(binding) {
            return Err(CHANGED);
        }
        // Check the same identity again inside the statement, so a rename,
        // drop or replacement between lookup and execution cannot redirect a call.
        let context = if self == Self::Listen {
            "SELECT binding"
        } else {
            "SELECT pg_catalog.current_setting('dbunk.debug_session')::pg_catalog.int4 AS handle"
        };
        let same_session = if self == Self::Listen {
            ""
        } else {
            " AND api.previous OPERATOR(pg_catalog.=) api.binding"
        };
        // pldebugger calls RelationNameGetTupleDesc with bare names. Change
        // the path only inside the admitted autocommit transaction. Listing
        // pg_temp last prevents its usual implicit precedence over relations.
        // Materialize first, then check the actual relation OIDs visible to
        // the C functions against the extension's declared result types.
        let guard = format!(
            "(WITH pinned AS MATERIALIZED (
               {context}, api.breakpoint_rel, api.var_rel, api.frame_rel,
                 pg_catalog.set_config('search_path',
                   pg_catalog.format('pg_catalog, %I, pg_temp', api.schema_name), true) AS local_path
               FROM ({API}) api
               WHERE api.binding OPERATOR(pg_catalog.=) '{binding}'
                 AND api.schema_name OPERATOR(pg_catalog.=) {}{same_session}
             ) SELECT * FROM pinned
               WHERE pg_catalog.pg_table_is_visible(pinned.breakpoint_rel)
                 AND pg_catalog.pg_table_is_visible(pinned.var_rel)
                 AND pg_catalog.pg_table_is_visible(pinned.frame_rel))",
            crate::quote_literal(schema)
        );
        // Insert the identifier last. No catalog-provided text is rescanned
        // for placeholders, even when a schema is named like a marker.
        let (before, after) = template.split_once(CONTEXT).ok_or(MISSING)?;
        let name = crate::quote_double(schema);
        Ok(format!(
            "{}{}{}",
            before.replace(SCHEMA, &name),
            guard,
            after.replace(SCHEMA, &name)
        ))
    }

    pub async fn resolve(self, client: &tokio_postgres::Client) -> Result<String, &'static str> {
        self.bind(client, self.sql()).await
    }

    pub(crate) async fn resolve_plan(
        self,
        client: &tokio_postgres::Client,
        plan: &mut ExecutionPlan,
    ) -> Result<(), &'static str> {
        let sql = match &plan.shape {
            ExecutionShape::Script { sql, .. } => sql,
            ExecutionShape::CursorRead { statement, .. }
            | ExecutionShape::BoundCommand { statement, .. } => statement,
        };
        let resolved = self.bind(client, sql).await?;
        Self::install(plan, resolved);
        Ok(())
    }

    fn install(plan: &mut ExecutionPlan, resolved: String) {
        // Listen changes a session setting, so policy correctly classifies
        // it as a write. After approval its SELECT still returns a row.
        match &mut plan.shape {
            ExecutionShape::Script { sql, .. } => *sql = resolved,
            ExecutionShape::CursorRead { statement, .. } => *statement = resolved,
            ExecutionShape::BoundCommand { values, .. } => {
                plan.shape = ExecutionShape::CursorRead {
                    statement: resolved,
                    values: values.clone(),
                    row_limit: None,
                };
            }
        }
    }

    pub fn needs_input(self) -> bool {
        matches!(
            self,
            Self::Listen | Self::SelectFrame | Self::Add | Self::Remove | Self::Source
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DebugCommand::{self, *},
        CHANGED, MISSING,
    };
    use crate::postgres::sql_params::{plan_execution, ExecutionShape, ParameterValue};

    #[test]
    fn plan_binding_preserves_input_values_and_never_rewrites_a_user_script() {
        for command in [
            Listen,
            Wait,
            Stack,
            StepInto,
            StepOver,
            Continue,
            Variables,
            Breakpoints,
            Add,
            Remove,
            Source,
            SelectFrame,
        ] {
            let parameters = super::super::Backend::describe_query_parameters(command.sql())
                .unwrap()
                .names
                .into_iter()
                .enumerate()
                .map(|(i, name)| ParameterValue {
                    name,
                    value: Some((i + 1).to_string()),
                })
                .collect::<Vec<_>>();
            for limit in [None, Some(500)] {
                let input = command.needs_input().then_some(parameters.as_slice());
                let mut plan = plan_execution(command.sql().to_owned(), input, limit).unwrap();
                assert_eq!(DebugCommand::planned(&plan), Some(command));
                let binding = "4:9:12:13,14";
                let resolved = command
                    .qualify(plan.policy_sql(), "Debug Tools", binding, Some(binding))
                    .unwrap();
                DebugCommand::install(&mut plan, resolved);
                if command.needs_input() {
                    assert!(plan.policy_sql().contains(super::SCHEMA));
                    let ExecutionShape::CursorRead {
                        statement, values, ..
                    } = plan.shape
                    else {
                        panic!("parameterized debugger command needs a result set");
                    };
                    assert!(statement.contains(r#""Debug Tools".pldbg_"#));
                    assert!(statement.contains("$1::pg_catalog.text"));
                    assert_eq!(
                        values.0,
                        parameters
                            .iter()
                            .map(|p| p.value.clone())
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
        let script = format!("SELECT 1; {}", Stack.sql());
        let plan = plan_execution(script, None, None).unwrap();
        assert_eq!(DebugCommand::planned(&plan), None);
    }

    #[test]
    fn extension_identity_must_match_and_its_name_is_quoted_once() {
        let pin = "1:2:3:4,5";
        let schema = r#"x"';__dbunk_pldbgapi__"#;
        let sql = Listen.qualify(Listen.sql(), schema, pin, None).unwrap();
        assert!(sql.contains(r#""x""';__dbunk_pldbgapi__".pldbg_create_listener()"#));
        assert!(sql.contains(r#"E'x"'';__dbunk_pldbgapi__'"#));
        for stale in [
            None,
            Some("2:2:3:4,5"),
            Some("1:2:8:4,5"),
            Some("1:2:3:6,7"),
        ] {
            assert_eq!(Stack.qualify(Stack.sql(), schema, pin, stale), Err(CHANGED));
        }
        assert_eq!(Listen.qualify(Listen.sql(), "x\n", pin, None), Err(MISSING));
        assert_eq!(
            Listen.qualify(Listen.sql(), schema, "0' OR TRUE", None),
            Err(MISSING)
        );
    }

    #[test]
    fn debugger_keeps_runtime_values_in_named_parameters() {
        for (command, names) in [
            (Listen, vec!["function_oid", "target_pid"]),
            (Add, vec!["function_oid", "line"]),
            (Remove, vec!["function_oid", "line"]),
            (Source, vec!["function_oid"]),
            (SelectFrame, vec!["frame"]),
            (Continue, vec![]),
            (Wait, vec![]),
        ] {
            assert_eq!(
                super::super::Backend::describe_query_parameters(command.sql())
                    .unwrap()
                    .names,
                names
            );
            assert_eq!(command.needs_input(), !names.is_empty());
        }
    }
}
