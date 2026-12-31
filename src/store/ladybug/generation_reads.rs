#[cfg(test)]
use super::escape_ladybug_string;
#[cfg(test)]
use super::Connection;
#[cfg(test)]
use super::Result;
#[cfg(test)]
use super::RowResult;
#[cfg(test)]
use super::STAGING_TTL_SECS;

#[cfg(test)]
pub(super) fn clear_abandoned_staging(conn: &Connection, namespace: &str, now: i64) -> Result<()> {
    let cutoff = now.saturating_sub(STAGING_TTL_SECS);
    let query = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' AND s.created_at < {cutoff} DELETE s",
        escape_ladybug_string(namespace)
    );
    conn.query(&query)?;
    Ok(())
}

/// Published source pointers: `(source_key, active_generation,
/// previous_generation)`. `previous_generation` is 0 for a store upgraded from
/// before the column existed, or for a source that has published once.
#[cfg(test)]
pub(super) fn ingest_pointers_of(
    conn: &Connection,
    namespace: &str,
) -> Result<Vec<(String, u64, u64)>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' AND g.active_generation > 0 RETURN g.source_key, g.active_generation, g.previous_generation",
        escape_ladybug_string(namespace)
    );
    let mut out = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let source = format!("{}", row[0]);
        let active = format!("{}", row[1]).parse::<i64>().unwrap_or(0).max(0) as u64;
        let previous = format!("{}", row[2]).parse::<i64>().unwrap_or(0).max(0) as u64;
        if active > 0 {
            out.push((source, active, previous));
        }
    }
    Ok(out)
}

/// Each source's recorded previous generation (the rollback target).
#[cfg(test)]
pub(super) fn previous_generations_of(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (g:IngestGeneration) WHERE g.namespace = '{}' RETURN g.previous_generation",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        if let Ok(g) = format!("{}", row[0]).parse::<i64>() {
            if g > 0 {
                gens.insert(g as u64);
            }
        }
    }
    Ok(gens)
}

#[cfg(test)]
pub(super) fn staging_generations_at(
    conn: &Connection,
    namespace: &str,
    now: i64,
) -> Result<std::collections::HashSet<u64>> {
    let query = format!(
        "MATCH (s:StagingGeneration) WHERE s.namespace = '{}' RETURN s.generation, s.base_generation, s.created_at",
        escape_ladybug_string(namespace)
    );
    let mut gens = std::collections::HashSet::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let created_at = format!("{}", row[2]).parse::<i64>().unwrap_or(0);
        if now.saturating_sub(created_at) > STAGING_TTL_SECS {
            continue;
        }
        for index in [0usize, 1usize] {
            if let Ok(g) = format!("{}", row[index]).parse::<i64>() {
                if g > 0 {
                    gens.insert(g as u64);
                }
            }
        }
    }
    Ok(gens)
}

/// The generations an ingest has allocated but not published or aborted.
///
/// One `StagingGeneration` row per in-flight ingest, so overlapping ingests of
/// one source are both protected (a scalar on the pointer row would lose the
/// older one). Publish/abort delete only their own generation's row. A staged
/// generation is not superseded, so retention must never prune it: the ingest
/// would publish a pointer onto deleted rows.
#[cfg(test)]
pub(super) fn staging_generations_of(
    conn: &Connection,
    namespace: &str,
) -> Result<std::collections::HashSet<u64>> {
    staging_generations_at(conn, namespace, chrono::Utc::now().timestamp())
}
