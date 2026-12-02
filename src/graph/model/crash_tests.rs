use super::*;

fn seed(tx: &Transaction) -> Result<()> {
    let body = json!({"messages":[{"role":"user","content":"fixture"}]}).to_string();
    let rev = revision(tx, &json!({"request.json":STANDARD.encode(body)}))?;
    put(
        tx,
        "task",
        "t",
        &json!({"inputs":{"prompt":rev},"model_grant":{
        "model":"fixture","alias":"local","budget":1}}),
    )?;
    put(tx, "turn", "t", &json!("owner"))?;
    put(
        tx,
        "host_policy",
        "owner",
        &json!({"revision":"allow","default":"allow","effects":[]}),
    )?;
    put(
        tx,
        "graph",
        "t",
        &json!({"revision":1,"events":[],"nodes":{
        "n":{"id":"n","kind":"model","model":"local","inputs":{"request":{"input":"prompt"}}}},
        "activity":{"n":{"id":"a","attempt":1,"status":"queued"}}}),
    )
}

fn count_send() -> Result<()> {
    // The external service sees a committed send intent on a new connection.
    assert_eq!(get(&connect()?, "model_call", "a")?["state"], "sending");
    File::options()
        .create(true)
        .append(true)
        .open(root()?.join("sends"))?
        .write_all(b"x")?;
    Ok(())
}

fn backend(_: &Value, route: &str, _: Option<&Value>) -> Result<Value> {
    Ok(match route {
        "show" => json!({"details":{"format":"gguf"},"model_info":{"general.architecture":"test"}}),
        "chat" => {
            count_send()?;
            json!({"done":true,"message":{"content":"ok"}})
        }
        "ps" => json!({"models":[]}),
        _ => anyhow::bail!("unexpected model operation"),
    })
}

#[test]
fn model_send_crashes_preserve_unknown_without_resending() -> Result<()> {
    if let Ok(phase) = std::env::var("AN_TEST_PHASE") {
        let mut db = connect()?;
        match phase.as_str() {
            "reserve" => {
                let tx = db.transaction()?;
                seed(&tx)?;
                tx.commit()?;
                let mut graph = get(&db, "graph", "t")?;
                let lock = instances::lock(&db, "t")?;
                crate::store::crash_at_commit(&db, "after1");
                scheduler::advance(&mut db, "t", &mut graph, &lock)?;
            }
            "execute" => {
                assert_eq!(get(&db, "model_call", "a")?["state"], "reserved");
                assert_eq!(
                    get(&db, "graph", "t")?["activity"]["n"]["status"],
                    "running"
                );
                crate::store::crash_at_commit(&db, &std::env::var("AN_TEST_CUT")?);
                execute(&mut db, "a", try_lease("a")?.unwrap(), backend)?;
            }
            "reopen" => {
                let cut = std::env::var("AN_TEST_CUT")?;
                if cut == "before1" {
                    // A real worker may resume only the provably unsent reservation.
                    execute(&mut db, "a", try_lease("a")?.unwrap(), backend)?;
                }
                for _ in 0..3 {
                    wake("t")?;
                }
                let status = if matches!(cut.as_str(), "before1" | "after2") {
                    "done"
                } else {
                    "unknown"
                };
                assert_eq!(get(&db, "graph", "t")?["activity"]["n"]["status"], status);
                if status == "unknown" {
                    assert_eq!(get(&db, "model_call", "a")?["state"], "unknown");
                }
                let sends = root()?.join("sends");
                let count = if sends.exists() {
                    fs::read(sends)?.len()
                } else {
                    0
                };
                assert_eq!(count, usize::from(cut != "after1"));
            }
            _ => anyhow::bail!("unknown test phase"),
        }
        return Ok(());
    }
    for cut in ["before1", "after1", "before2", "after2"] {
        let dir = std::env::temp_dir().join(uid());
        for phase in ["reserve", "execute", "reopen"] {
            let result = Command::new(std::env::current_exe()?)
                .args(["--exact", "graph::model::crash_tests::model_send_crashes_preserve_unknown_without_resending"])
                .env_clear().env("AN_HOME",&dir).env("AN_TURN","owner")
                .env("AN_TEST_CUT", cut).env("AN_TEST_PHASE", phase).status()?;
            assert_eq!(
                result.code(),
                Some(if phase == "reopen" { 0 } else { 86 }),
                "{phase} {cut}"
            );
        }
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}
