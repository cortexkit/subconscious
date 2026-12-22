mod doctor;

fn main() -> Result<std::process::ExitCode, Box<dyn std::error::Error + Send + Sync>> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("doctor")) {
        return Ok(doctor::run());
    }
    serve()?;
    Ok(std::process::ExitCode::SUCCESS)
}

#[tokio::main]
async fn serve() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut args = std::env::args_os().skip(1);
    let mut connection = None;
    while let Some(arg) = args.next() {
        if arg == "--subc" {
            connection = args.next().map(std::path::PathBuf::from);
        }
    }
    let connection = connection.ok_or("ck-inspect requires --subc <connection file>")?;
    ck_inspect::serve(&connection).await
}
