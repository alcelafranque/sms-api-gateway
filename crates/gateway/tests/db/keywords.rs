use std::time::Duration;

use gateway::apps::{self, CreateApp, UpdateApp};
use sqlx::PgPool;

use crate::create_app;

async fn try_create(pool: &PgPool, name: &str, keywords: &str) -> anyhow::Result<()> {
    let req = CreateApp {
        name: name.into(),
        admin: false,
        webhook_url: None,
        keywords: vec![keywords.into()],
        daily_quota: None,
    };
    apps::create(pool, req).await.map(drop)
}

async fn set_keywords(pool: &PgPool, name: &str, keywords: &str) -> anyhow::Result<Vec<String>> {
    let req = UpdateApp {
        keywords: Some(vec![keywords.into()]),
        ..UpdateApp::default()
    };
    let (app, _) = apps::update(pool, name, req).await?.expect("app exists");
    Ok(app.inbound_keywords)
}

/// Asserts that `result` is an error naming each of `names`, quoted.
fn assert_refused(result: anyhow::Result<impl Sized>, names: &[&str]) {
    let err = result.err().expect("refused").to_string();
    for name in names {
        assert!(err.contains(&format!("{name:?}")), "{err}");
    }
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn keywords_are_single_words_owned_by_one_app(pool: PgPool) {
    create_app(&pool, "billing", None, &["PAY"], false).await;
    create_app(&pool, "agenda", None, &["RDV"], false).await;
    apps::set_enabled(&pool, "agenda", false).await.unwrap();

    // Routing only compares the first word of an SMS.
    assert_refused(
        try_create(&pool, "shop", "order,pay now").await,
        &["pay now"],
    );
    // Taken by an app, enabled or not.
    assert_refused(try_create(&pool, "shop", "pay").await, &["PAY", "billing"]);
    assert_refused(
        try_create(&pool, "shop", "SHOP, rdv").await,
        &["RDV", "agenda"],
    );
    assert!(apps::find_by_name(&pool, "shop").await.unwrap().is_none());

    assert_refused(
        set_keywords(&pool, "billing", "PAY,RDV").await,
        &["RDV", "agenda"],
    );
    assert_refused(
        set_keywords(&pool, "billing", "PAY NOW").await,
        &["PAY NOW"],
    );
    let billing = apps::find_by_name(&pool, "billing").await.unwrap().unwrap();
    assert_eq!(billing.inbound_keywords, ["PAY"]);

    // An app keeps its own keywords, and a keyword it gives up is free.
    assert_eq!(
        set_keywords(&pool, "agenda", "rdv,agenda").await.unwrap(),
        ["AGENDA", "RDV"]
    );
    assert!(set_keywords(&pool, "billing", "").await.unwrap().is_empty());
    try_create(&pool, "shop", "pay").await.unwrap();
}

#[sqlx::test(migrator = "gateway::db::MIGRATOR")]
async fn concurrent_commands_cannot_share_a_keyword(pool: PgPool) {
    // Another command gives LATE to an app and has not committed yet.
    let mut other = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO apps (id, name, key_prefix, key_hash, inbound_keywords)
         VALUES (gen_random_uuid(), 'late', '000000000000', '\\x00', '{LATE}')",
    )
    .execute(&mut *other)
    .await
    .unwrap();

    let create = tokio::spawn({
        let pool = pool.clone();
        async move { try_create(&pool, "racer", "late").await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !create.is_finished(),
        "the keyword check waits for the other command"
    );
    other.commit().await.unwrap();

    assert_refused(create.await.unwrap(), &["LATE", "late"]);
}
