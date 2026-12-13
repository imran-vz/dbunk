use super::*;
use crate::backend::profile;

fn png(len: usize) -> Vec<u8> {
    let mut bytes = PNG_SIGNATURE.to_vec();
    bytes.resize(len.max(PNG_SIGNATURE.len()), 7);
    bytes
}

async fn fixture() -> (tempfile::TempDir, Backend) {
    let directory = profile::directory();
    let backend = Backend::open_fixture(&directory.path().canonicalize().unwrap())
        .await
        .unwrap();
    (directory, backend)
}

async fn raw(backend: &Backend, value: &str) {
    let value = value.to_owned();
    backend
        .call(move |state| async move {
            crate::storage::set_setting(&state.pool, KEY, &value)
                .await
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
}

#[test]
fn marks_round_trip_through_the_record_format() {
    let mut marks = ProjectMarks::new();
    marks.insert(
        "Payments 東京".into(),
        ProjectMark::Color {
            color: ProjectColor::Teal,
        },
    );
    marks.insert("Acme".into(), ProjectMark::Image { png: png(64) });
    let encoded = encode(&marks).unwrap();
    let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(value["version"], 1);
    assert_eq!(value["marks"]["Payments 東京"]["kind"], "color");
    assert_eq!(value["marks"]["Payments 東京"]["color"], "teal");
    assert_eq!(value["marks"]["Acme"]["kind"], "image");
    assert_eq!(decode(&encoded), marks);
}

#[test]
fn unreadable_records_read_as_empty_and_bad_entries_are_dropped() {
    assert!(decode("not json").is_empty());
    assert!(decode(r#"{"version":2,"marks":{}}"#).is_empty());
    assert!(decode(r#"{"version":1,"marks":{},"extra":1}"#).is_empty());
    let mixed = r#"{"version":1,"marks":{
        "Good":{"kind":"color","color":"red"},
        "   ":{"kind":"color","color":"red"},
        "Fake":{"kind":"image","png":"aGVsbG8="}
    }}"#;
    assert_eq!(
        decode(mixed).into_iter().collect::<Vec<_>>(),
        vec![(
            "Good".to_owned(),
            ProjectMark::Color {
                color: ProjectColor::Red
            }
        )]
    );
    // An unknown colour fails the whole record: it is a newer format.
    assert!(decode(r#"{"version":1,"marks":{"A":{"kind":"color","color":"plaid"}}}"#).is_empty());
}

#[test]
fn checks_refuse_bad_projects_and_images() {
    let color = ProjectMark::Color {
        color: ProjectColor::Blue,
    };
    assert_eq!(check("Acme", Some(&color)), Ok(()));
    assert_eq!(check("Acme", None), Ok(()));
    assert_eq!(
        check(" ", Some(&color)),
        Err(ProjectMarkError::InvalidProject)
    );
    assert_eq!(
        check("a\0b", Some(&color)),
        Err(ProjectMarkError::InvalidProject)
    );
    assert_eq!(
        check(&"x".repeat(MAX_PROJECT_NAME_BYTES + 1), None),
        Err(ProjectMarkError::InvalidProject)
    );
    assert_eq!(
        check(
            "Acme",
            Some(&ProjectMark::Image {
                png: b"GIF89a".to_vec()
            })
        ),
        Err(ProjectMarkError::InvalidImage)
    );
    assert_eq!(
        check(
            "Acme",
            Some(&ProjectMark::Image {
                png: png(MAX_PROJECT_IMAGE_BYTES + 1)
            })
        ),
        Err(ProjectMarkError::InvalidImage)
    );
    assert_eq!(
        check(
            "Acme",
            Some(&ProjectMark::Image {
                png: png(MAX_PROJECT_IMAGE_BYTES)
            })
        ),
        Ok(())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_and_clear_keep_other_projects() {
    let (_directory, backend) = fixture().await;
    assert!(backend.project_marks().await.unwrap().is_empty());
    let teal = ProjectMark::Color {
        color: ProjectColor::Teal,
    };
    let image = ProjectMark::Image { png: png(128) };
    backend
        .set_project_mark("Acme".into(), Some(teal.clone()))
        .await
        .unwrap();
    let both = backend
        .set_project_mark("Billing".into(), Some(image.clone()))
        .await
        .unwrap();
    assert_eq!(both.len(), 2);
    assert_eq!(backend.project_marks().await.unwrap(), both);

    // Replacing one project's mark leaves the other alone.
    let replaced = backend
        .set_project_mark("Acme".into(), Some(image.clone()))
        .await
        .unwrap();
    assert_eq!(replaced.get("Acme"), Some(&image));
    assert_eq!(replaced.get("Billing"), Some(&image));

    let cleared = backend.set_project_mark("Acme".into(), None).await.unwrap();
    assert_eq!(cleared.keys().collect::<Vec<_>>(), vec!["Billing"]);
    assert_eq!(backend.project_marks().await.unwrap(), cleared);

    // A refused change stores nothing.
    assert_eq!(
        backend
            .set_project_mark(
                "Acme".into(),
                Some(ProjectMark::Image {
                    png: b"nope".to_vec()
                })
            )
            .await,
        Err(ProjectMarkError::InvalidImage)
    );
    assert_eq!(backend.project_marks().await.unwrap(), cleared);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_record_is_replaced_by_the_next_change() {
    let (_directory, backend) = fixture().await;
    raw(&backend, "{\"version\":99}").await;
    assert!(backend.project_marks().await.unwrap().is_empty());
    let marks = backend
        .set_project_mark(
            "Acme".into(),
            Some(ProjectMark::Color {
                color: ProjectColor::Pink,
            }),
        )
        .await
        .unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(backend.project_marks().await.unwrap(), marks);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_mark_count_is_bounded_but_existing_projects_can_change() {
    let (_directory, backend) = fixture().await;
    let color = ProjectMark::Color {
        color: ProjectColor::Gray,
    };
    let mut marks = ProjectMarks::new();
    for index in 0..MAX_PROJECT_MARKS {
        marks.insert(format!("Project {index}"), color.clone());
    }
    raw(&backend, &encode(&marks).unwrap()).await;
    assert_eq!(
        backend
            .set_project_mark("One too many".into(), Some(color.clone()))
            .await,
        Err(ProjectMarkError::Full)
    );
    let changed = backend
        .set_project_mark(
            "Project 0".into(),
            Some(ProjectMark::Color {
                color: ProjectColor::Red,
            }),
        )
        .await
        .unwrap();
    assert_eq!(changed.len(), MAX_PROJECT_MARKS);
    // Clearing is always allowed, even when full.
    let cleared = backend
        .set_project_mark("Project 1".into(), None)
        .await
        .unwrap();
    assert_eq!(cleared.len(), MAX_PROJECT_MARKS - 1);
}
