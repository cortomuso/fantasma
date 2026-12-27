use fantasma_store::{ClientMetadata, Db, TokenHash};
use sqlx::PgPool;
use uuid::Uuid;

fn hash(seed: u8) -> TokenHash {
    [seed; 32]
}

fn metadata(application_type: &str, method: &str) -> ClientMetadata {
    ClientMetadata {
        name: "Fanta App".into(),
        redirect_uris: vec!["https://app.example/callback".into()],
        application_type: application_type.into(),
        token_endpoint_auth_method: method.into(),
        grant_types: vec!["authorization_code".into()],
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn registers_and_manages_a_client_with_its_token(pool: PgPool) {
    let db = Db::from_pool(pool);
    let client = db
        .register_client(
            &metadata("web", "client_secret_post"),
            Some(&hash(1)),
            &hash(2),
        )
        .await
        .expect("register");
    assert_eq!(client.token_endpoint_auth_method, "client_secret_post");
    assert_eq!(client.grant_types, ["authorization_code"]);
    assert_eq!(
        db.client(client.id).await.expect("find"),
        Some(client.clone())
    );
    assert_eq!(
        db.registered_client(client.id, &hash(2))
            .await
            .expect("find"),
        Some(client.clone())
    );
    assert_eq!(
        db.registered_client(client.id, &hash(3))
            .await
            .expect("find"),
        None
    );

    let mut changed = metadata("web", "client_secret_basic");
    changed.name = "Fanta App 2".into();
    changed.grant_types.push("refresh_token".into());
    assert_eq!(
        db.update_client(client.id, &hash(3), &changed)
            .await
            .expect("update"),
        None,
        "the wrong token changes nothing"
    );
    let updated = db
        .update_client(client.id, &hash(2), &changed)
        .await
        .expect("update")
        .expect("updated");
    assert_eq!(updated.name, "Fanta App 2");
    assert_eq!(updated.secret_hash, client.secret_hash);
    assert_eq!(updated.created_at, client.created_at);

    assert!(!db.delete_client(client.id, &hash(3)).await.expect("delete"));
    assert!(db.delete_client(client.id, &hash(2)).await.expect("delete"));
    assert_eq!(db.client(client.id).await.expect("find"), None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn operator_clients_cannot_be_managed_by_token(pool: PgPool) {
    let db = Db::from_pool(pool);
    let client = db
        .create_client("web", "Ops", &["https://ops.example/cb".into()], None)
        .await
        .expect("create");
    assert_eq!(client.grant_types, ["authorization_code", "refresh_token"]);
    assert_eq!(
        db.registered_client(client.id, &hash(2))
            .await
            .expect("find"),
        None
    );
    assert!(!db.delete_client(client.id, &hash(2)).await.expect("delete"));
    assert!(
        !db.delete_client(Uuid::nil(), &hash(2))
            .await
            .expect("delete")
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_schema_keeps_secrets_and_methods_consistent(pool: PgPool) {
    let db = Db::from_pool(pool);
    for (metadata, secret) in [
        (metadata("web", "none"), Some(hash(1))),
        (metadata("web", "client_secret_basic"), None),
        (metadata("native", "client_secret_basic"), Some(hash(1))),
        (metadata("desktop", "none"), None),
    ] {
        let error = db
            .register_client(&metadata, secret.as_ref(), &hash(2))
            .await
            .expect_err("inconsistent");
        assert!(error.to_string().contains("check constraint"), "{error}");
    }
}
