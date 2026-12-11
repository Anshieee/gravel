//! i18n application coverage for the server-rendered pages added after the
//! initial workspace/settings shell pass. These tests live here (not in
//! `tests/http.rs`) so the i18n batch stays merge-clean.

use std::path::Path;

use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, header},
    response::Response,
};
use tempfile::TempDir;
use tower::ServiceExt;
use workbench::{
    server::Server,
    store::{Store, ThreadSettings},
};

fn app(dir: &TempDir, store: &Store) -> Result<Router> {
    Ok(Server::new(
        store.clone(),
        dir.path().join("worktrees"),
        None,
        None,
    )?
    .router())
}

async fn get_with(
    app: &Router,
    path: &str,
    accept_language: Option<&str>,
    cookie: Option<&str>,
) -> Result<Response> {
    let mut request = Request::get(path).header(header::HOST, "127.0.0.1:7878");
    if let Some(value) = accept_language {
        request = request.header(header::ACCEPT_LANGUAGE, value);
    }
    if let Some(value) = cookie {
        request = request.header(header::COOKIE, value);
    }
    Ok(app.clone().oneshot(request.body(Body::empty())?).await?)
}

async fn text(response: Response) -> Result<String> {
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024).await?;
    Ok(String::from_utf8(bytes.to_vec())?)
}

fn sha256_hex(value: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, value.as_bytes());
    digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn panel_tracker_onboarding_and_usage_pages_follow_negotiated_locale() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &ThreadSettings {
            title: "Localization thread".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
    )?;
    std::fs::write(directory.path().join("notes.txt"), "hello\n")?;
    let router = app(&directory, &store)?;

    // Files panel: headings and empty-state labels, not just the shell.
    let page = text(
        get_with(&router, &format!("/thread/{}/files", thread.id), Some("de-DE,de;q=0.9"), None)
            .await?,
    )
    .await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Dateien"), "{page}");
    assert!(
        page.contains("notes.txt"),
        "file listing should still render: {page}"
    );

    // Terminal panel: translated body copy and working-directory label.
    let page = text(
        get_with(
            &router,
            &format!("/thread/{}/terminal", thread.id),
            Some("de-DE,de;q=0.9"),
            None,
        )
        .await?,
    )
    .await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Arbeitsverzeichnis"), "{page}");
    assert!(page.contains("Einmaliger Befehl"), "{page}");

    // Schedules panel: schedule form labels and the localized panel title.
    let page = text(
        get_with(
            &router,
            &format!("/thread/{}/schedules", thread.id),
            Some("de-DE,de;q=0.9"),
            None,
        )
        .await?,
    )
    .await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Geplante Aufgaben"), "{page}");
    assert!(page.contains("Verzögerung in Sekunden"), "{page}");
    assert!(page.contains("Prompt planen"), "{page}");

    // Search panel.
    let page = text(
        get_with(&router, "/search?q=missing", Some("de-DE,de;q=0.9"), None).await?,
    )
    .await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(
        page.contains("Thread-Titel und Nachrichten durchsuchen"),
        "{page}"
    );
    assert!(
        page.contains("Keine passenden Titel oder Nachrichten."),
        "{page}"
    );

    // Issue tracker browse page.
    let page = text(get_with(&router, "/issues", Some("de-DE,de;q=0.9"), None).await?).await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Issue-Tracker"), "{page}");
    assert!(page.contains("Team- oder Projektschlüssel"), "{page}");

    // Pull-request inbox: shell localizes; the rebuilt panel's filter
    // copy is literal English and its empty state renders with no
    // projects.
    let page = text(
        get_with(&router, "/pull-requests", Some("de-DE,de;q=0.9"), None).await?,
    )
    .await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Search pull requests, or label:bug"), "{page}");
    assert!(page.contains("No pull requests"), "{page}");

    // Usage page (counts are formatted through the locale formatter).
    let page = text(get_with(&router, "/usage", Some("de-DE,de;q=0.9"), None).await?).await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Arbeitsbereich"), "{page}");
    assert!(page.contains("Threads nach Anbieter"), "{page}");

    // Onboarding page.
    let page = text(get_with(&router, "/welcome", Some("de-DE,de;q=0.9"), None).await?).await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Agents verwalten"), "{page}");
    assert!(page.contains("Projektordner"), "{page}");

    // English remains the fallback when no locale is negotiated.
    let page = text(get_with(&router, "/usage", None, None).await?).await?;
    assert!(page.contains("<html lang=\"en\""), "{page}");
    assert!(page.contains("Threads by provider"), "{page}");
    Ok(())
}

#[tokio::test]
async fn guest_page_and_settings_body_copy_localize_in_english_and_french() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &ThreadSettings {
            title: "Guest localization".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
    )?;
    let now = now_secs();
    let credential = "guest-credential";
    store.create_guest_share(
        "share-i18n",
        thread.id,
        &sha256_hex(credential),
        "127.0.0.1:7878",
        now,
        now + 3_600,
    )?;
    // Redeeming records the display name; the page still needs the link
    // credential on the first request after redemption.
    store.redeem_guest_share("share-i18n", "Camille")?;
    let router = app(&directory, &store)?;

    let french = text(
        get_with(
            &router,
            &format!("/guest?share=share-i18n&credential={credential}"),
            Some("fr-FR,fr;q=0.9"),
            None,
        )
        .await?,
    )
    .await?;
    assert!(french.contains("<html lang=\"fr\""), "{french}");
    assert!(french.contains("Suivi en tant que"), "{french}");
    assert!(french.contains("Vos messages proposés"), "{french}");
    assert!(french.contains("Aucun pour l’instant."), "{french}");

    let english = text(
        get_with(
            &router,
            &format!("/guest?share=share-i18n&credential={credential}"),
            None,
            None,
        )
        .await?,
    )
    .await?;
    assert!(english.contains("Watching as"), "{english}");
    assert!(english.contains("Your proposed messages"), "{english}");

    // Missing-share error page uses the negotiated catalog.
    let missing = text(get_with(&router, "/guest", Some("fr-FR,fr;q=0.9"), None).await?).await?;
    assert!(missing.contains("<html lang=\"fr\""), "{missing}");
    assert!(
        missing.contains("Ce lien invité n’a pas d’identifiant de partage."),
        "{missing}"
    );

    // Settings body copy that now comes from the catalogs.
    let archived = text(
        get_with(&router, "/settings/archived", Some("fr-FR,fr;q=0.9"), None).await?,
    )
    .await?;
    assert!(archived.contains("Aucun fil archivé"), "{archived}");
    assert!(
        archived.contains("Les fils archivés apparaîtront ici."),
        "{archived}"
    );

    let about = text(
        get_with(&router, "/settings/about", Some("fr-FR,fr;q=0.9"), None).await?,
    )
    .await?;
    assert!(
        about.contains("Version actuelle de l’application."),
        "{about}"
    );

    let schedules = text(
        get_with(
            &router,
            "/settings/scheduled-tasks",
            Some("fr-FR,fr;q=0.9"),
            None,
        )
        .await?,
    )
    .await?;
    assert!(schedules.contains("Aucune tâche planifiée"), "{schedules}");
    Ok(())
}

#[tokio::test]
async fn transcript_locale_timestamp_and_number_formatting_are_locale_aware() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &ThreadSettings {
            title: "Timestamp thread".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
    )?;
    store.add_message(thread.id, "user", "Hello")?;
    let created_at = store
        .snapshot(thread.id)?
        .expect("snapshot")
        .messages[0]
        .created_at;
    let router = app(&directory, &store)?;

    // `locale` mode must use the locale-aware formatter, not 24h UTC.
    let page = text(
        get_with(
            &router,
            &format!("/transcript/{}", thread.id),
            Some("de-DE,de;q=0.9"),
            Some("workbench_timestamp_format=locale"),
        )
        .await?,
    )
    .await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    let expected = workbench::i18n::format_datetime("de", created_at);
    assert!(page.contains(&expected), "expected {expected:?} in {page}");

    // The explicit 12-hour mode still renders the AM/PM form.
    let page = text(
        get_with(
            &router,
            &format!("/transcript/{}", thread.id),
            Some("de-DE,de;q=0.9"),
            Some("workbench_timestamp_format=12-hour"),
        )
        .await?,
    )
    .await?;
    assert!(page.contains("UTC"), "{page}");
    assert!(page.contains("AM") || page.contains("PM"), "{page}");

    // Number formatting is shared with the usage panel.
    assert_eq!(workbench::i18n::format_number("de", 1_234), "1.234");
    assert_eq!(workbench::i18n::format_number("en", 1_234), "1,234");
    Ok(())
}
