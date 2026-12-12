//! PL/pgSQL debugger commands for a single dedicated, autocommit query tab.
//! The extension owns the target and frame selection. Store its handle on
//! the PostgreSQL backend so reconnects cannot replay stale session IDs.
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

const LISTEN: &str = "
WITH target AS MATERIALIZED (
    SELECT a.pid, p.oid
    FROM pg_catalog.pg_stat_activity a
    JOIN pg_catalog.pg_proc p ON p.oid = :function_oid::text::oid
    JOIN pg_catalog.pg_language l ON p.prolang = l.oid
    WHERE a.pid = :target_pid::text::int AND a.pid <> pg_catalog.pg_backend_pid()
      AND a.usename = SESSION_USER AND a.datname = pg_catalog.current_database()
      AND a.backend_type = 'client backend' AND l.lanname = 'plpgsql'
), listener AS MATERIALIZED (
    SELECT t.*, public.pldbg_create_listener() AS handle FROM target t
), armed AS MATERIALIZED (
    SELECT l.* FROM listener l
    WHERE public.pldbg_set_global_breakpoint(l.handle, l.oid, -1, l.pid)
)
SELECT pid AS target_pid, oid AS function_oid,
       pg_catalog.set_config('dbunk.debug_session', handle::text, false) AS debugger_session
FROM armed";

macro_rules! call {
    ($name:literal $(,$args:literal)?) => {
        concat!("SELECT * FROM public.pldbg_", $name, "(pg_catalog.current_setting('dbunk.debug_session')::int", $(", ",$args,)? ")")
    };
}

impl DebugCommand {
    pub fn sql(self) -> &'static str {
        match self {
            Self::Targets => "SELECT pg_catalog.pg_backend_pid() AS target_pid, p.oid AS function_oid,
                n.nspname AS schema, p.proname AS routine, pg_catalog.pg_get_function_identity_arguments(p.oid) AS arguments
                FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
                JOIN pg_catalog.pg_language l ON l.oid = p.prolang
                WHERE l.lanname = 'plpgsql' AND pg_catalog.has_function_privilege(p.oid, 'EXECUTE')
                ORDER BY n.nspname, p.proname, p.oid",
            Self::Listen => LISTEN,
            // Do not expand a volatile composite expression with (f()).*.
            // PostgreSQL can call it once per output column.
            Self::Wait => "WITH target AS MATERIALIZED (
                SELECT public.pldbg_wait_for_target(pg_catalog.current_setting('dbunk.debug_session')::int) AS pid)
                SELECT t.pid, bp.* FROM target t CROSS JOIN LATERAL public.pldbg_wait_for_breakpoint(
                   CASE WHEN t.pid IS NOT NULL THEN pg_catalog.current_setting('dbunk.debug_session')::int END) bp",
            Self::StepInto => call!("step_into"),
            Self::StepOver => call!("step_over"),
            Self::Continue => call!("continue"),
            Self::Stack => call!("get_stack"),
            Self::SelectFrame => call!("select_frame",":frame::text::int"),
            Self::Variables => call!("get_variables"),
            Self::Breakpoints => call!("get_breakpoints"),
            Self::Add => call!("set_breakpoint",":function_oid::text::oid, :line::text::int"),
            Self::Remove => call!("drop_breakpoint",":function_oid::text::oid, :line::text::int"),
            Self::Source => "SELECT n AS line, source FROM pg_catalog.unnest(pg_catalog.string_to_array(
                public.pldbg_get_source(pg_catalog.current_setting('dbunk.debug_session')::int, :function_oid::text::oid),
                pg_catalog.chr(10))) WITH ORDINALITY AS lines(source, n)",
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
    use super::DebugCommand::*;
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
