//! Per-project sidebar marks: a colour or a small PNG the user picked for the
//! project switcher. Cosmetic local configuration in `app_settings`. An
//! unreadable or unknown record reads as empty, and the next change replaces
//! it; a single bad entry is dropped on read instead of hiding the others.
use super::Backend;
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};
use std::{collections::BTreeMap, fmt};

#[cfg(test)]
mod tests;

const KEY: &str = "native.project-marks";
const VERSION: u32 = 1;
/// Projects with a custom mark.
pub const MAX_PROJECT_MARKS: usize = 128;
/// Longest project name a mark is stored for.
pub const MAX_PROJECT_NAME_BYTES: usize = 512;
/// The app stores a small square PNG; anything larger was not scaled.
pub const MAX_PROJECT_IMAGE_BYTES: usize = 32 * 1024;
/// The whole stored record, so loading it stays cheap.
pub const MAX_PROJECT_MARKS_BYTES: usize = 1024 * 1024;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProjectColor {
    Red,
    Orange,
    Yellow,
    Green,
    Teal,
    Blue,
    Purple,
    Pink,
    Gray,
}

impl ProjectColor {
    pub const ALL: [Self; 9] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Teal,
        Self::Blue,
        Self::Purple,
        Self::Pink,
        Self::Gray,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Teal => "Teal",
            Self::Blue => "Blue",
            Self::Purple => "Purple",
            Self::Pink => "Pink",
            Self::Gray => "Gray",
        }
    }
}

/// What the project switcher shows for one project. Absent means the dbunk
/// mark.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ProjectMark {
    /// The project's initial on a colour tile.
    Color { color: ProjectColor },
    /// A square PNG, already scaled down by the app.
    Image {
        #[serde(with = "png_base64")]
        png: Vec<u8>,
    },
}

pub type ProjectMarks = BTreeMap<String, ProjectMark>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectMarkError {
    InvalidProject,
    InvalidImage,
    Full,
    Storage,
    Unavailable,
}

impl fmt::Display for ProjectMarkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidProject => "This project name cannot have a custom icon",
            Self::InvalidImage => "The project image is not a small PNG",
            Self::Full => "Too many projects have custom icons",
            Self::Storage => "Could not save the project icon",
            Self::Unavailable => "The profile is busy; try again",
        })
    }
}

impl std::error::Error for ProjectMarkError {}

mod png_base64 {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    version: u32,
    marks: ProjectMarks,
}

fn valid_project(project: &str) -> bool {
    !project.trim().is_empty() && project.len() <= MAX_PROJECT_NAME_BYTES && !project.contains('\0')
}

fn valid_mark(mark: &ProjectMark) -> bool {
    match mark {
        ProjectMark::Color { .. } => true,
        ProjectMark::Image { png } => {
            png.len() <= MAX_PROJECT_IMAGE_BYTES && png.starts_with(&PNG_SIGNATURE)
        }
    }
}

fn check(project: &str, mark: Option<&ProjectMark>) -> Result<(), ProjectMarkError> {
    if !valid_project(project) {
        return Err(ProjectMarkError::InvalidProject);
    }
    if mark.is_some_and(|mark| !valid_mark(mark)) {
        return Err(ProjectMarkError::InvalidImage);
    }
    Ok(())
}

/// Reads leniently: a record this build cannot use is empty, and an entry
/// that fails validation is skipped.
fn decode(encoded: &str) -> ProjectMarks {
    if encoded.len() > MAX_PROJECT_MARKS_BYTES {
        log::warn!("project marks record is too large; ignoring it");
        return ProjectMarks::new();
    }
    let record: Record = match serde_json::from_str(encoded) {
        Ok(record) => record,
        Err(error) => {
            log::warn!("project marks record is unreadable: {error}");
            return ProjectMarks::new();
        }
    };
    if record.version != VERSION {
        log::warn!("project marks record has version {}", record.version);
        return ProjectMarks::new();
    }
    record
        .marks
        .into_iter()
        .filter(|(project, mark)| valid_project(project) && valid_mark(mark))
        .take(MAX_PROJECT_MARKS)
        .collect()
}

fn encode(marks: &ProjectMarks) -> Result<String, ProjectMarkError> {
    let encoded = serde_json::to_string(&Record {
        version: VERSION,
        marks: marks.clone(),
    })
    .map_err(|_| ProjectMarkError::Storage)?;
    if encoded.len() > MAX_PROJECT_MARKS_BYTES {
        return Err(ProjectMarkError::Full);
    }
    Ok(encoded)
}

async fn read(conn: &mut SqliteConnection) -> Result<ProjectMarks, ProjectMarkError> {
    let encoded: Option<String> =
        sqlx::query_scalar("SELECT value FROM app_settings WHERE key = ?")
            .bind(KEY)
            .fetch_optional(conn)
            .await
            .map_err(|_| ProjectMarkError::Storage)?;
    Ok(encoded.as_deref().map(decode).unwrap_or_default())
}

async fn load(pool: &SqlitePool) -> Result<ProjectMarks, ProjectMarkError> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|_| ProjectMarkError::Storage)?;
    read(&mut conn).await
}

/// One read-modify-write transaction, so two windows changing different
/// projects never drop each other's marks.
async fn store(
    pool: &SqlitePool,
    project: String,
    mark: Option<ProjectMark>,
) -> Result<ProjectMarks, ProjectMarkError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|_| ProjectMarkError::Storage)?;
    let mut marks = read(&mut tx).await?;
    match mark {
        Some(mark) => {
            if !marks.contains_key(&project) && marks.len() >= MAX_PROJECT_MARKS {
                return Err(ProjectMarkError::Full);
            }
            marks.insert(project, mark);
        }
        None => {
            marks.remove(&project);
        }
    }
    let encoded = encode(&marks)?;
    sqlx::query(
        "INSERT INTO app_settings (key, value, updated_at)
         VALUES (?, ?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
    )
    .bind(KEY)
    .bind(encoded)
    .bind(crate::storage::now())
    .execute(&mut *tx)
    .await
    .map_err(|_| ProjectMarkError::Storage)?;
    tx.commit().await.map_err(|_| ProjectMarkError::Storage)?;
    Ok(marks)
}

impl Backend {
    /// Every stored project mark. Available while disconnected.
    pub async fn project_marks(&self) -> Result<ProjectMarks, ProjectMarkError> {
        self.call(|state| async move { Ok(load(&state.pool).await) })
            .await
            .map_err(|_| ProjectMarkError::Unavailable)?
    }

    /// Sets or clears (`None`) one project's mark and returns every mark as
    /// committed.
    pub async fn set_project_mark(
        &self,
        project: String,
        mark: Option<ProjectMark>,
    ) -> Result<ProjectMarks, ProjectMarkError> {
        check(&project, mark.as_ref())?;
        self.call(move |state| async move { Ok(store(&state.pool, project, mark).await) })
            .await
            .map_err(|_| ProjectMarkError::Unavailable)?
    }
}
