use clap::{Parser, Subcommand, ValueEnum};
use sqlx::{ConnectOptions, Row};
use std::io::Read;
use uuid::Uuid;
#[derive(Parser)]
#[command(
    about = "Privileged project/key administration through MIGRATION_DATABASE_URL (never the web runtime role)"
)]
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
impl Scope {
    fn value(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Control => "control",
            Self::Admin => "admin",
        }
    }
}
#[derive(Subcommand)]
enum Command {
    Create {
        #[arg(long)]
        project_id: Uuid,
        #[arg(long)]
        user_id: Uuid,
        #[arg(long)]
        name: String,
        #[arg(long, value_enum)]
        scope: Scope,
    },
    List {
        #[arg(long)]
        project_id: Uuid,
    },
    Revoke {
        id: Uuid,
    },
    /// Create/update a limited runtime login. Read its nonempty password from stdin, never argv.
    ProvisionRuntimeRole {
        #[arg(long)]
        role: String,
    },
}
fn quoted_identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let url = std::env::var("MIGRATION_DATABASE_URL").map_err(|_| {
        anyhow::anyhow!(
            "MIGRATION_DATABASE_URL is required; privileged commands never use DATABASE_URL"
        )
    })?;
    let options = url
        .parse::<sqlx::postgres::PgConnectOptions>()?
        .disable_statement_logging();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    match args.command{
 Command::Create{project_id,user_id,name,scope}=>{
  anyhow::ensure!(!name.trim().is_empty()&&name.len()<=100,"name must contain 1..100 bytes");
  let mut tx=pool.begin().await?;
  let row=sqlx::query("SELECT m.id,m.version,m.role FROM project_memberships m JOIN users u ON u.id=m.user_id WHERE m.project_id=$1 AND m.user_id=$2 AND m.status='active' AND u.disabled_at IS NULL AND EXISTS(SELECT 1 FROM external_identities e WHERE e.user_id=u.id AND e.issuer='https://accounts.google.com') FOR SHARE OF m,u").bind(project_id).bind(user_id).fetch_optional(&mut *tx).await?.ok_or_else(||anyhow::anyhow!("active Google-linked project member required"))?;
  let role:String=row.try_get("role")?;
  let allowed=matches!(role.as_str(),"admin"|"member"|"viewer")&&(scope.value()=="read"||scope.value()=="control"&&matches!(role.as_str(),"admin"|"member")||scope.value()=="admin"&&role=="admin");
  anyhow::ensure!(allowed,"scope exceeds current membership role");
  let key=format!("sbe_{}{}",Uuid::new_v4().simple(),Uuid::new_v4().simple());
  sqlx::query("INSERT INTO api_keys(id,name,key_hash,scope,project_id,user_id,membership_id,membership_version,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,now()+interval '90 days')").bind(Uuid::new_v4()).bind(name).bind(starkbot_backend::auth::key_hash(&key)).bind(scope.value()).bind(project_id).bind(user_id).bind(row.try_get::<Uuid,_>("id")?).bind(row.try_get::<i64,_>("version")?).execute(&mut *tx).await?;
  tx.commit().await?;
  println!("{key}");
 },
 Command::List{project_id}=>{for row in sqlx::query("SELECT id,name,scope,user_id,expires_at,revoked_at FROM api_keys WHERE project_id=$1 ORDER BY created_at,id LIMIT 1000").bind(project_id).fetch_all(&pool).await?{println!("{}\t{}\t{}\t{}\t{}\t{}",row.try_get::<Uuid,_>("id")?,row.try_get::<String,_>("name")?,row.try_get::<String,_>("scope")?,row.try_get::<Option<Uuid>,_>("user_id")?.map(|v|v.to_string()).unwrap_or_else(||"unattributed".into()),row.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("expires_at")?.map(|v|v.to_rfc3339()).unwrap_or_else(||"none".into()),if row.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("revoked_at")?.is_some(){"revoked"}else{"active"});}},
 Command::Revoke{id}=>{let result=sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,clock_timestamp()) WHERE id=$1").bind(id).execute(&pool).await?;anyhow::ensure!(result.rows_affected()==1,"key not found");println!("Revoked {id}");},
 Command::ProvisionRuntimeRole{role}=>{
  anyhow::ensure!(!role.is_empty()&&role.len()<=63&&role.as_bytes()[0].is_ascii_lowercase()&&role.bytes().all(|v|v.is_ascii_lowercase()||v.is_ascii_digit()||v==b'_'),"role must be a lowercase SQL identifier (max 63 bytes)");
  let current:String=sqlx::query_scalar("SELECT current_user::text").fetch_one(&pool).await?;
  anyhow::ensure!(role!=current,"runtime role must differ from migration role");
  let owns:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_class c JOIN pg_roles r ON r.oid=c.relowner JOIN pg_namespace n ON n.oid=c.relnamespace WHERE r.rolname=$1 AND n.nspname='public') OR EXISTS(SELECT 1 FROM pg_database d JOIN pg_roles r ON r.oid=d.datdba WHERE d.datname=current_database() AND r.rolname=$1) OR EXISTS(SELECT 1 FROM pg_namespace n JOIN pg_roles r ON r.oid=n.nspowner WHERE n.nspname='public' AND r.rolname=$1)").bind(&role).fetch_one(&pool).await?;
  anyhow::ensure!(!owns,"runtime role already owns database/schema/objects; use a separate new role");
  let memberships:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_auth_members m JOIN pg_roles r ON r.oid=m.member WHERE r.rolname=$1)").bind(&role).fetch_one(&pool).await?;
  anyhow::ensure!(!memberships,"runtime role must not have role memberships; use a separate new role");
  let mut password=String::new();
  std::io::stdin().read_to_string(&mut password)?;
  let password=password.trim_end_matches(['\r','\n']);
  anyhow::ensure!(password.len()>=24&&password.len()<=1024&&!password.contains('\0'),"stdin password must contain 24..1024 bytes");
  let mut tx=pool.begin().await?;
  let exists:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_roles WHERE rolname=$1)").bind(&role).fetch_one(&mut *tx).await?;
  let ident=quoted_identifier(&role);
  let literal=password.replace('\\',"\\\\").replace('\'',"''");
  let statement=format!("{} ROLE {ident} LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOINHERIT PASSWORD E'{literal}'",if exists{"ALTER"}else{"CREATE"});
  sqlx::query(&statement).execute(&mut *tx).await?;
  let database:String=sqlx::query_scalar("SELECT current_database()").fetch_one(&mut *tx).await?;
  sqlx::query(&format!("REVOKE ALL ON DATABASE {} FROM {ident}",quoted_identifier(&database))).execute(&mut *tx).await?;
  sqlx::query(&format!("GRANT CONNECT ON DATABASE {} TO {ident}",quoted_identifier(&database))).execute(&mut *tx).await?;
  sqlx::query(&format!("REVOKE ALL ON SCHEMA public FROM {ident}")).execute(&mut *tx).await?;
  sqlx::query(&format!("GRANT USAGE ON SCHEMA public TO {ident}")).execute(&mut *tx).await?;
  let tables:Vec<String>=sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname='public' AND tablename<>'_sqlx_migrations'").fetch_all(&mut *tx).await?;
  for table in tables{
   sqlx::query(&format!("GRANT SELECT,INSERT,UPDATE,DELETE ON TABLE public.{} TO {ident}",quoted_identifier(&table))).execute(&mut *tx).await?;
  }
  sqlx::query(&format!("GRANT USAGE,SELECT ON ALL SEQUENCES IN SCHEMA public TO {ident}")).execute(&mut *tx).await?;
  tx.commit().await?;
  println!("Provisioned limited runtime role {role}. Set DATABASE_URL to that login and keep MIGRATION_DATABASE_URL operator-only.");
 }
}
    Ok(())
}
