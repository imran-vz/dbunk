//! Attachment passwords share the connection credential transaction. A renamed
//! schema, different path or different key mode requires an explicit new value.
use crate::SqliteAttachment;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

fn prefix(id: &str) -> String {
    format!("sqlite-attachment:{}:{id}:", id.len())
}

fn account(id: &str, attachment: &SqliteAttachment) -> String {
    let metadata = serde_json::to_vec(attachment).expect("serializable attachment metadata");
    format!("{}{:x}", prefix(id), Sha256::digest(metadata))
}

pub(super) fn remove(id: &str, secrets: &mut HashMap<String, String>) {
    let prefix = prefix(id);
    secrets.retain(|key, _| !key.starts_with(&prefix));
}

pub(crate) fn hydrate(
    id: &str,
    attachments: &mut [SqliteAttachment],
    secrets: &HashMap<String, String>,
) -> Result<(), String> {
    for file in attachments.iter_mut().filter(|a| a.needs_key()) {
        file.secret = secrets
            .get(&account(id, file))
            .cloned()
            .ok_or_else(|| missing(file))?;
    }
    Ok(())
}

fn missing(file: &SqliteAttachment) -> String {
    format!("Enter the attachment key for schema '{}'", file.schema)
}

#[cfg(feature = "isolated-profile")]
pub(super) fn save(
    id: &str,
    source: Option<&str>,
    attachments: &[SqliteAttachment],
    secrets: &mut HashMap<String, String>,
) -> Result<(), String> {
    let mut next = Vec::new();
    for file in attachments.iter().filter(|a| a.needs_key()) {
        let secret = if file.secret.is_empty() || source.is_some() {
            secrets
                .get(&account(source.unwrap_or(id), file))
                .cloned()
                .ok_or_else(|| missing(file))?
        } else {
            file.secret.clone()
        };
        next.push((account(id, file), secret));
    }
    remove(id, secrets);
    secrets.extend(next);
    Ok(())
}

#[cfg(all(test, feature = "isolated-profile"))]
mod tests {
    use super::*;
    #[test]
    fn secrets_follow_only_an_unchanged_attachment_and_are_retired_on_removal() {
        let mut secrets = HashMap::new();
        let mut files = [SqliteAttachment {
            schema: "archive".into(),
            path: "/data/archive.db".into(),
            key: crate::AttachmentKey::Passphrase,
            secret: "private value".into(),
            ..Default::default()
        }];
        assert!(!format!("{files:?}").contains("private value"));
        let metadata = serde_json::to_string(&files).unwrap();
        assert!(!metadata.contains("private value"));
        save("a", None, &files, &mut secrets).unwrap();
        files[0].secret.clear();
        save("b", Some("a"), &files, &mut secrets).unwrap();
        save("a", None, &[], &mut secrets).unwrap();
        assert!(hydrate("a", &mut files, &secrets).is_err());
        hydrate("b", &mut files, &secrets).unwrap();
        assert_eq!(files[0].secret, "private value");
        files[0].secret.clear();
        files[0].path.push('2');
        assert!(save("b", None, &files, &mut secrets).is_err());
        files[0].path.pop();
        files[0].key = crate::AttachmentKey::Raw;
        assert!(hydrate("b", &mut files, &secrets).is_err());
        remove("b", &mut secrets);
        assert!(secrets.is_empty());
    }
}
