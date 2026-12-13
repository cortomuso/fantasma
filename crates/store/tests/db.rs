use std::time::Duration;

use fantasma_store::{Config, Db};

fn config(read_url: Option<String>) -> Config {
    Config {
        write_url: std::env::var("DATABASE_URL").expect("DATABASE_URL"),
        read_url,
        max_connections: 2,
        acquire_timeout: Duration::from_secs(3),
    }
}

#[tokio::test]
async fn connects_migrates_and_pings_with_a_shared_pool() {
    let db = Db::connect(&config(None)).await.expect("connect");
    db.migrate().await.expect("migrate");
    db.ping().await.expect("ping");
}

#[tokio::test]
async fn connects_a_separate_read_pool() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let db = Db::connect(&config(Some(url))).await.expect("connect");
    db.ping().await.expect("ping");
    assert_eq!(db.write().size(), 1);
    assert_eq!(db.read().size(), 1);
}

#[tokio::test]
async fn reports_an_unreachable_database() {
    let mut config = config(None);
    config.write_url = "postgres://nobody@127.0.0.1:1/nothing".into();
    config.acquire_timeout = Duration::from_millis(200);
    assert!(Db::connect(&config).await.is_err());
}
