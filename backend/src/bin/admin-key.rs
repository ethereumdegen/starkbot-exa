use clap::{Parser, Subcommand, ValueEnum};
use sqlx::Row;
use uuid::Uuid;
#[derive(Parser)]
#[command(about = "Manage hash-only starkbot API keys directly through DATABASE_URL")]
struct Args {
    #[command(subcommand)]
    command: Command,
}
#[derive(Clone, ValueEnum)]
enum Scope {
    Read,
    Control,
    Admin,
}
#[derive(Subcommand)]
enum Command {
    Create {
        #[arg(long)]
        name: String,
        #[arg(long, value_enum)]
        scope: Scope,
    },
    List,
    Revoke {
        id: Uuid,
    },
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(
            &std::env::var("DATABASE_URL")
                .map_err(|_| anyhow::anyhow!("DATABASE_URL is required"))?,
        )
        .await?;
    match args.command {
        Command::Create { name, scope } => {
            anyhow::ensure!(
                !name.trim().is_empty() && name.len() <= 100,
                "name must contain 1..100 bytes"
            );
            let scope = match scope {
                Scope::Read => "read",
                Scope::Control => "control",
                Scope::Admin => "admin",
            };
            // Two independent OS-random UUIDs provide 244 random bits after version/variant bits.
            let key = format!("sbe_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            sqlx::query(
                "INSERT INTO api_keys(id,owner,name,key_hash,scope) VALUES($1,'owner',$2,$3,$4)",
            )
            .bind(Uuid::new_v4())
            .bind(name)
            .bind(starkbot_backend::auth::key_hash(&key))
            .bind(scope)
            .execute(&pool)
            .await?;
            println!("{key}");
        }
        Command::List => {
            let rows=sqlx::query("SELECT id,name,scope,created_at,revoked_at FROM api_keys WHERE owner='owner' ORDER BY created_at,id LIMIT 1000").fetch_all(&pool).await?;
            for row in rows {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    row.try_get::<Uuid, _>("id")?,
                    row.try_get::<String, _>("name")?,
                    row.try_get::<String, _>("scope")?,
                    row.try_get::<chrono::DateTime<chrono::Utc>, _>("created_at")?,
                    row.try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at")?
                        .map(|d| d.to_rfc3339())
                        .unwrap_or_else(|| "active".into())
                );
            }
        }
        Command::Revoke { id } => {
            let result=sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,clock_timestamp()) WHERE id=$1 AND owner='owner'").bind(id).execute(&pool).await?;
            anyhow::ensure!(result.rows_affected() == 1, "key not found");
            println!("Revoked {id}");
        }
    }
    Ok(())
}
