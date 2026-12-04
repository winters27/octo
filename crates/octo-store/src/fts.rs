//! SQL for an external-content FTS5 index kept in step with its table by triggers.

use crate::store::StoreError;

fn is_name(text: &str) -> bool {
    let mut bytes = text.bytes();
    matches!(bytes.next(), Some(first) if first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn check_name(text: &str) -> Result<(), StoreError> {
    if is_name(text) {
        Ok(())
    } else {
        Err(StoreError::Schema(format!("{text:?} is not a plain name")))
    }
}

/// An FTS5 table `fts` over `columns` of `content`, whose `key` is its INTEGER PRIMARY KEY, and the triggers
/// `<fts>_ai`, `<fts>_ad` and `<fts>_au` that keep it in step on insert, delete and update.
pub fn fts5_external(
    content: &str,
    key: &str,
    fts: &str,
    columns: &[&str],
    tokenize: &str,
) -> Result<String, StoreError> {
    check_name(content)?;
    check_name(key)?;
    check_name(fts)?;
    if columns.is_empty() {
        return Err(StoreError::Schema(
            "an FTS5 index needs at least one column".to_string(),
        ));
    }
    for column in columns {
        check_name(column)?;
    }
    if tokenize.contains('\'') {
        return Err(StoreError::Schema(format!(
            "{tokenize:?} is not a plain tokenizer"
        )));
    }
    let names = columns.join(", ");
    let new_values = columns
        .iter()
        .map(|column| format!("new.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    let old_values = columns
        .iter()
        .map(|column| format!("old.{column}"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!(
        "CREATE VIRTUAL TABLE {fts} USING fts5({names}, content='{content}', content_rowid='{key}', \
         tokenize='{tokenize}');\n\
         CREATE TRIGGER {fts}_ai AFTER INSERT ON {content} BEGIN\n\
         INSERT INTO {fts}(rowid, {names}) VALUES (new.{key}, {new_values});\n\
         END;\n\
         CREATE TRIGGER {fts}_ad AFTER DELETE ON {content} BEGIN\n\
         INSERT INTO {fts}({fts}, rowid, {names}) VALUES ('delete', old.{key}, {old_values});\n\
         END;\n\
         CREATE TRIGGER {fts}_au AFTER UPDATE ON {content} BEGIN\n\
         INSERT INTO {fts}({fts}, rowid, {names}) VALUES ('delete', old.{key}, {old_values});\n\
         INSERT INTO {fts}(rowid, {names}) VALUES (new.{key}, {new_values});\n\
         END;\n"
    ))
}

/// Rebuilds an external-content FTS5 index from its table.
pub fn fts5_rebuild(fts: &str) -> Result<String, StoreError> {
    check_name(fts)?;
    Ok(format!("INSERT INTO {fts}({fts}) VALUES ('rebuild');"))
}
