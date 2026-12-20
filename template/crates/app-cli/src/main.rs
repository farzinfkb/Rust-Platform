//! `app-cli migrate` applies every module's migrations;
//! `app-cli gen <dir>` writes `openapi.json` and `schema.ts` from the route table.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = match args.first().map(String::as_str) {
        Some("migrate") => migrate().await,
        Some("gen") => generate(args.get(1).map_or("generated", String::as_str)),
        _ => Err("usage: app-cli migrate | app-cli gen [dir]".into()),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("app-cli: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn migrate() -> Result<(), Box<dyn std::error::Error>> {
    let dev = std::env::var("APP_DEV").is_ok_and(|v| v == "1");
    let db = kit_db::Db::from_env(2, dev).await?;
    kit_db::migrate(&db, app_server::MIGRATIONS).await?;
    eprintln!("app-cli: migrations applied");
    Ok(())
}

fn generate(dir: &str) -> Result<(), Box<dyn std::error::Error>> {
    let doc = app_server::openapi();
    let json = serde_json::to_string_pretty(&doc)? + "\n";
    kit_tsgen::write_if_changed(format!("{dir}/openapi.json"), &json)?;
    kit_tsgen::write_if_changed(format!("{dir}/schema.ts"), &kit_tsgen::generate(&doc)?)?;
    eprintln!("app-cli: wrote {dir}/openapi.json and {dir}/schema.ts");
    Ok(())
}
