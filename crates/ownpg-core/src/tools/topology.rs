use futures_util::future::BoxFuture;

use super::{Call, Outcome, Route, route};
use crate::tool_specs;

const TOPOLOGY_DESCRIPTION: &str = "Report the cluster topology in one answer: whether this server is a primary or a standby, the current WAL position and the WAL file that carries it, every connected standby with its state, sync state, and replay lag in bytes, every replication slot with the WAL it still holds, and one verdict row that says whether a failover target exists and whether it is synchronous; a role without pg_read_all_stats cannot see that, and the row then says that the standby state is hidden. Read it before a planned switchover, when a lag alarm fires, or when you need to know whether a failover would lose committed transactions.";

fn topology_sql() -> String {
    let position = "CASE WHEN pg_catalog.pg_is_in_recovery() THEN pg_catalog.pg_last_wal_replay_lsn() ELSE pg_catalog.pg_current_wal_lsn() END";
    format!(
        "SELECT 'verdict' AS kind, 'cluster' AS name, \
         CASE WHEN pg_catalog.pg_is_in_recovery() THEN 'standby' \
              WHEN (SELECT count(*) FROM pg_catalog.pg_stat_replication) = 0 THEN 'no failover target' \
              WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_stat_replication WHERE sync_state IS NULL) THEN 'standby state hidden' \
              WHEN (SELECT count(*) FROM pg_catalog.pg_stat_replication WHERE sync_state = 'sync') = 0 THEN 'asynchronous only' \
              ELSE 'synchronous standby' END AS state, \
         NULL::int8 AS lag_bytes, \
         (SELECT count(*) FROM pg_catalog.pg_stat_replication)::text || ' standby(s), ' || \
         CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_stat_replication WHERE sync_state IS NULL) THEN 'unknown' \
              ELSE (SELECT count(*) FROM pg_catalog.pg_stat_replication WHERE sync_state = 'sync')::text END || ' synchronous, ' || \
         (SELECT count(*) FROM pg_catalog.pg_replication_slots)::text || ' slot(s), database ' || current_database()::text AS detail \
         UNION ALL \
         SELECT 'wal', CASE WHEN pg_catalog.pg_is_in_recovery() THEN 'replay position' ELSE 'write position' END, \
         'current', NULL::int8, \
         ({position})::text || ' in ' || COALESCE(pg_catalog.pg_walfile_name({position}), 'an unknown WAL file') \
         UNION ALL \
         SELECT 'standby', COALESCE(s.client_addr::text, s.application_name, 'local'), s.state, \
         CASE WHEN pg_catalog.pg_is_in_recovery() \
              THEN pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_last_wal_replay_lsn(), s.replay_lsn) \
              ELSE pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), s.replay_lsn) END::int8, \
         'sync ' || COALESCE(s.sync_state, 'unknown') || ', sent ' || COALESCE(s.sent_lsn::text, '-') || ', replay ' || COALESCE(s.replay_lsn::text, '-') \
         FROM pg_catalog.pg_stat_replication s \
         UNION ALL \
         SELECT 'slot', s.slot_name::text, CASE WHEN s.active THEN 'active' ELSE 'inactive' END, \
         CASE WHEN pg_catalog.pg_is_in_recovery() \
              THEN pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_last_wal_replay_lsn(), s.restart_lsn) \
              ELSE pg_catalog.pg_wal_lsn_diff(pg_catalog.pg_current_wal_lsn(), s.restart_lsn) END::int8, \
         s.slot_type::text || CASE WHEN s.database IS NULL THEN '' ELSE ', database ' || s.database::text END \
         FROM pg_catalog.pg_replication_slots s \
         ORDER BY kind, name"
    )
}

pub fn topology(call: Call, _args: super::health::NoArgs) -> BoxFuture<'static, Outcome> {
    Box::pin(async move {
        let sql = topology_sql();
        let outcome = super::monitoring::run_catalog(&call, "topology", &sql, 1_000).await;
        super::monitoring::with_statistics_note(&call, outcome, super::monitoring::names_a_standby)
            .await
    })
}

pub fn routes() -> crate::error::Result<Vec<Route>> {
    Ok(vec![route::<
        super::health::NoArgs,
        crate::shape::ResultSet,
        _,
    >(
        &tool_specs::PG_TOPOLOGY,
        TOPOLOGY_DESCRIPTION,
        topology,
    )?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::verify;

    #[test]
    fn the_topology_statement_is_one_select_with_a_verdict_and_a_role_aware_lag() {
        let sql = topology_sql();
        let classification = verify(&sql, &["SelectStmt"]).unwrap();
        assert!(classification.refusals.is_empty(), "{sql}");
        assert!(sql.contains("'no failover target'"));
        assert!(sql.contains("'asynchronous only'"));
        assert!(sql.contains("'standby state hidden'"));
        assert!(sql.contains("pg_catalog.pg_stat_replication"));
        assert!(sql.contains("pg_catalog.pg_replication_slots"));
        assert_eq!(sql.matches("pg_catalog.pg_is_in_recovery()").count(), 6);
    }
}
