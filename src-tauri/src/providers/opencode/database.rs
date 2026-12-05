use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::Duration,
};

use rusqlite::{types::ValueRef, Connection, OpenFlags, Row};
use serde_json::Value;

use crate::pricing::ModelPricing;

use super::record::{
    parse_message, parse_part, ParsedMessage, ParsedPart, UsageRecord, EPOCH_MILLISECONDS_THRESHOLD,
};

const PROVIDER_JSON: &str = "COALESCE(\
    json_extract(m.data,'$.providerID'),\
    json_extract(m.data,'$.providerId'),\
    json_extract(m.data,'$.provider_id'),\
    json_extract(m.data,'$.model.providerID'),\
    json_extract(m.data,'$.model.providerId'))";
/// v2 message types that record model usage.
const V2_USAGE_TYPES: &str = "('assistant','compaction')";
const V1_MIGRATION_COMPLETED: &str = "EXISTS(SELECT 1 FROM kv \
    WHERE key = 'migration.v1-v2' AND json_valid(value) \
      AND json_extract(value,'$.phase') = 'completed')";
#[derive(Debug, Default)]
pub(crate) struct DatabaseUsage {
    pub(crate) records: Vec<UsageRecord>,
}

pub(crate) enum DatabaseRead {
    Missing,
    Usable(DatabaseUsage),
}

pub(crate) fn read_database(
    path: &Path,
    cutoff_ms: i64,
    pricing: &ModelPricing,
) -> Result<DatabaseRead, ()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DatabaseRead::Missing)
        }
        Err(_) => return Err(()),
    }

    let connection = open_read_only(path)?;
    let schema = inspect_schema(&connection)?;
    let mut records = Vec::new();
    if let Some(v2) = &schema.v2 {
        let messages = load_messages(&connection, v2, cutoff_ms)?;
        records.extend(
            messages
                .into_iter()
                .map(|message| message.into_usage(&[], pricing)),
        );
    }
    if let Some(legacy) = &schema.legacy {
        let mut messages = load_messages(&connection, legacy, cutoff_ms)?;
        let parts = load_parts(&connection, &schema, cutoff_ms, &messages)?;
        for message in messages.drain(..) {
            let message_parts = parts
                .get(&message.message_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            records.push(message.into_usage(message_parts, pricing));
        }
    }
    Ok(DatabaseRead::Usable(DatabaseUsage { records }))
}

pub(crate) fn has_hosted_usage(path: &Path) -> Result<bool, ()> {
    let connection = open_read_only(path)?;
    let schema = inspect_schema(&connection)?;
    let mut probes = Vec::new();
    if let Some(v2) = &schema.v2 {
        let join = v2.session_join_sql();
        let cost = numeric_cost_sql("m");
        probes.push(format!(
            "EXISTS(\
                SELECT 1 FROM session_message m{join} \
                WHERE m.type IN {V2_USAGE_TYPES} \
                  AND json_valid(m.data) \
                  AND {PROVIDER_JSON} IN ('opencode-go','opencode') \
                  AND {cost} \
                LIMIT 1)"
        ));
    }
    if let Some(legacy) = &schema.legacy {
        let join = legacy.session_join_sql();
        let cost = hosted_cost_sql(schema.part.is_some());
        probes.push(format!(
            "EXISTS(\
                SELECT 1 FROM message m{join} \
                WHERE json_valid(m.data) \
                  AND json_extract(m.data,'$.role') = 'assistant' \
                  AND {PROVIDER_JSON} IN ('opencode-go','opencode') \
                  AND {cost} \
                LIMIT 1)"
        ));
    }
    let sql = format!("SELECT {}", probes.join(" OR "));
    connection
        .query_row(&sql, [], |row| row.get::<_, bool>(0))
        .map_err(|_| ())
}

fn numeric_cost_sql(alias: &str) -> String {
    format!(
        "((json_type({alias}.data,'$.cost') IN ('integer','real') \
            AND json_extract({alias}.data,'$.cost') >= 0) OR \
          (json_type({alias}.data,'$.costUSD') IN ('integer','real') \
            AND json_extract({alias}.data,'$.costUSD') >= 0))"
    )
}

fn hosted_cost_sql(has_parts: bool) -> String {
    let message_cost = numeric_cost_sql("m");
    if !has_parts {
        return message_cost;
    }
    let part_cost = numeric_cost_sql("p");
    format!(
        "({message_cost} OR EXISTS(\
            SELECT 1 FROM part p \
            WHERE p.message_id = m.id \
              AND json_valid(p.data) \
              AND json_extract(p.data,'$.type') IN ('step-finish','step_finish') \
              AND {part_cost}))"
    )
}

pub(super) fn open_read_only(path: &Path) -> Result<Connection, ()> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| ())?;
    connection
        .busy_timeout(Duration::from_millis(150))
        .map_err(|_| ())?;
    Ok(connection)
}

/// OpenCode v2 writes `session_message`, keyed by `session_v2`, and keeps the
/// legacy `message`, `part` and `session` tables after migrating them.
struct DatabaseSchema {
    v2: Option<MessageSchema>,
    legacy: Option<MessageSchema>,
    part: Option<PartSchema>,
}

struct MessageSchema {
    table: &'static str,
    session_table: &'static str,
    type_column: bool,
    time_created: bool,
    join_sessions: bool,
    /// Extra condition that excludes rows superseded by another table.
    exclude: Option<String>,
}

struct PartSchema {
    time_created: bool,
}

impl MessageSchema {
    fn session_join_sql(&self) -> String {
        if self.join_sessions {
            format!(
                " INNER JOIN {} s ON s.id = m.session_id",
                self.session_table
            )
        } else {
            String::new()
        }
    }
}

fn inspect_schema(connection: &Connection) -> Result<DatabaseSchema, ()> {
    let v2 = table_columns(connection, "session_message")?
        .filter(|columns| has_columns(columns, &["id", "session_id", "type", "data"]))
        .map(|columns| -> Result<_, ()> {
            Ok(MessageSchema {
                table: "session_message",
                session_table: "session_v2",
                type_column: true,
                time_created: columns.contains("time_created"),
                join_sessions: has_table_column(connection, "session_v2", "id")?,
                exclude: None,
            })
        })
        .transpose()?;
    let legacy = table_columns(connection, "message")?
        .filter(|columns| has_columns(columns, &["id", "session_id", "data"]))
        .map(|columns| -> Result<_, ()> {
            Ok(MessageSchema {
                table: "message",
                session_table: "session",
                type_column: false,
                time_created: columns.contains("time_created"),
                join_sessions: has_table_column(connection, "session", "id")?,
                exclude: v2
                    .as_ref()
                    .map(|v2| migrated_legacy_filter(connection, v2))
                    .transpose()?,
            })
        })
        .transpose()?;
    if v2.is_none() && legacy.is_none() {
        return Err(());
    }
    let part = match legacy {
        Some(_) => table_columns(connection, "part")?.and_then(|columns| {
            has_columns(&columns, &["message_id", "data"]).then(|| PartSchema {
                time_created: columns.contains("time_created"),
            })
        }),
        None => None,
    };
    Ok(DatabaseSchema { v2, legacy, part })
}

/// OpenCode copies each legacy session into v2 under the same message IDs, so
/// v2 rows win. Legacy rows the copy skips, such as compaction summaries,
/// still count. Once the migration has completed, a session absent from v2
/// was deleted there and its legacy rows no longer count.
fn migrated_legacy_filter(connection: &Connection, v2: &MessageSchema) -> Result<String, ()> {
    let mut filter = "NOT EXISTS(SELECT 1 FROM session_message v WHERE v.id = m.id)".to_owned();
    if v2.join_sessions && has_table_column(connection, "kv", "value")? {
        filter.push_str(&format!(
            " AND (NOT {V1_MIGRATION_COMPLETED} \
                OR EXISTS(SELECT 1 FROM session_v2 v WHERE v.id = m.session_id))"
        ));
    }
    Ok(filter)
}

fn has_columns(columns: &HashSet<String>, required: &[&str]) -> bool {
    required.iter().all(|column| columns.contains(*column))
}

fn has_table_column(connection: &Connection, table: &str, column: &str) -> Result<bool, ()> {
    Ok(table_columns(connection, table)?.is_some_and(|columns| columns.contains(column)))
}

fn table_columns(connection: &Connection, table: &str) -> Result<Option<HashSet<String>>, ()> {
    let exists = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|_| ())?;
    if !exists {
        return Ok(None);
    }

    let mut statement = connection
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|_| ())?;
    let mut rows = statement.query([]).map_err(|_| ())?;
    let mut columns = HashSet::new();
    while let Some(row) = rows.next().map_err(|_| ())? {
        if let Some(name) = row_text(row, 1) {
            columns.insert(name);
        }
    }
    Ok(Some(columns))
}

fn load_messages(
    connection: &Connection,
    schema: &MessageSchema,
    cutoff_ms: i64,
) -> Result<Vec<ParsedMessage>, ()> {
    let time = if schema.time_created {
        "m.time_created"
    } else {
        "NULL"
    };
    let kind = if schema.type_column { "m.type" } else { "NULL" };
    let table = schema.table;
    let join = schema.session_join_sql();
    let mut conditions = Vec::new();
    if schema.type_column {
        conditions.push(format!("m.type IN {V2_USAGE_TYPES}"));
    }
    if schema.time_created {
        conditions.push(timestamp_condition("m.time_created"));
    }
    conditions.extend(schema.exclude.clone());
    let filter = where_sql(&conditions);
    let sql =
        format!("SELECT m.id, m.session_id, {time}, m.data, {kind} FROM {table} m{join}{filter}");
    let mut statement = connection.prepare(&sql).map_err(|_| ())?;
    let mut rows = if schema.time_created {
        statement
            .query(rusqlite::params![
                cutoff_ms,
                cutoff_ms.div_euclid(1_000),
                EPOCH_MILLISECONDS_THRESHOLD
            ])
            .map_err(|_| ())?
    } else {
        statement.query([]).map_err(|_| ())?
    };
    let mut messages = Vec::new();
    while let Some(row) = rows.next().map_err(|_| ())? {
        let Some(message_id) = row_text(row, 0).and_then(non_empty) else {
            continue;
        };
        let Some(session_id) = row_text(row, 1).and_then(non_empty) else {
            continue;
        };
        let column_timestamp = row_i64(row, 2);
        let Some(data) = row_text(row, 3) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let column_type = row_text(row, 4);
        let Some(message) = parse_message(
            session_id,
            message_id,
            column_timestamp,
            column_type.as_deref(),
            &value,
        ) else {
            continue;
        };
        if message.timestamp.timestamp_millis() >= cutoff_ms {
            messages.push(message);
        }
    }
    Ok(messages)
}

fn load_parts(
    connection: &Connection,
    schema: &DatabaseSchema,
    cutoff_ms: i64,
    messages: &[ParsedMessage],
) -> Result<HashMap<String, Vec<ParsedPart>>, ()> {
    let (Some(legacy), Some(part_schema)) = (&schema.legacy, &schema.part) else {
        return Ok(HashMap::new());
    };
    let message_ids = messages
        .iter()
        .map(|message| message.message_id.as_str())
        .collect::<HashSet<_>>();
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let filter = if legacy.time_created {
        where_sql(&[timestamp_condition("m.time_created")])
    } else if part_schema.time_created {
        where_sql(&[timestamp_condition("p.time_created")])
    } else {
        String::new()
    };
    let sql = format!(
        "SELECT p.message_id, p.data FROM part p \
         INNER JOIN message m ON m.id = p.message_id{filter}"
    );
    let mut statement = connection.prepare(&sql).map_err(|_| ())?;
    let mut rows = if legacy.time_created || part_schema.time_created {
        statement
            .query(rusqlite::params![
                cutoff_ms,
                cutoff_ms.div_euclid(1_000),
                EPOCH_MILLISECONDS_THRESHOLD
            ])
            .map_err(|_| ())?
    } else {
        statement.query([]).map_err(|_| ())?
    };
    let mut parts = HashMap::<String, Vec<ParsedPart>>::new();
    while let Some(row) = rows.next().map_err(|_| ())? {
        let Some(message_id) = row_text(row, 0) else {
            continue;
        };
        if !message_ids.contains(message_id.as_str()) {
            continue;
        }
        let Some(data) = row_text(row, 1) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(part) = parse_part(&value) else {
            continue;
        };
        parts.entry(message_id).or_default().push(part);
    }
    Ok(parts)
}

fn timestamp_condition(column: &str) -> String {
    format!("({column} >= ?1 OR ({column} >= ?2 AND {column} < ?3))")
}

fn where_sql(conditions: &[String]) -> String {
    if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    }
}

fn row_text(row: &Row<'_>, index: usize) -> Option<String> {
    match row.get_ref(index).ok()? {
        ValueRef::Text(value) | ValueRef::Blob(value) => {
            std::str::from_utf8(value).ok().map(str::to_owned)
        }
        _ => None,
    }
}

fn row_i64(row: &Row<'_>, index: usize) -> Option<i64> {
    match row.get_ref(index).ok()? {
        ValueRef::Integer(value) => Some(value),
        ValueRef::Real(value) if value.is_finite() => Some(value.trunc() as i64),
        ValueRef::Text(value) => std::str::from_utf8(value).ok()?.parse().ok(),
        _ => None,
    }
}

fn non_empty(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref().trim();
    (!value.is_empty()).then(|| value.to_owned())
}
