#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::var("MIGRATION_DATABASE_URL")
        .map_err(|_| anyhow::anyhow!("MIGRATION_DATABASE_URL is required; DATABASE_URL is reserved for the limited runtime role"))?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    starkbot_backend::MIGRATOR.run(&pool).await?;
    println!("Project-only schema installed using migration credentials");
    Ok(())
}
