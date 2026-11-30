use super::*;
fn executable(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    path.is_file()
        && std::ffi::CString::new(path.as_os_str().as_bytes())
            .is_ok_and(|p| unsafe { libc::access(p.as_ptr(), libc::X_OK) } == 0)
}

pub(super) async fn execute(action: Server) -> Result<()> {
    match action {
        Server::Register {
            name,
            argv,
            artifact_tools,
        } => {
            ensure!(
                !name.is_empty()
                    && name.len() <= 32
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "Invalid server name"
            );
            let path = if argv[0].contains('/') {
                PathBuf::from(&argv[0])
            } else {
                env::split_paths(&env::var_os("PATH").unwrap_or_default())
                    .map(|p| p.join(&argv[0]))
                    .find(|p| executable(p))
                    .context("Executable not found")?
            };
            let cwd = env::current_dir()?;
            let path = cwd.join(path);
            ensure!(executable(&path), "Executable not found");
            let mut config = json!({"command":path,"args":argv[1..],"cwd":cwd});
            if !artifact_tools.is_empty() {
                config["artifact_tools"] = json!(artifact_tools);
            }
            let mut db = connect()?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !find(&tx, "server", &name)?.is_some_and(|s| s["config"] == config) {
                put(
                    &tx,
                    "server",
                    &name,
                    &json!({"revision":uid(),"config":config}),
                )?;
            }
            tx.commit()?;
        }
        Server::Tools { name } => {
            let (_, tools) = peer(&get(&connect()?, "server", &name)?["config"]).await?;
            println!("{}", json!(tools));
        }
    }
    Ok(())
}
