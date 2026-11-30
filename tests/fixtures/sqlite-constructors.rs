// Compiled, never executed: every rusqlite 0.36 connection constructor is covered.
use rusqlite::{Connection as Db, OpenFlags};

#[allow(dead_code)]
fn constructors() -> rusqlite::Result<()> {
    let _ = Db::open(":memory:")?;
    let _ = Db::open_in_memory()?;
    let _ = Db::open_with_flags(":memory:", OpenFlags::default())?;
    let _ = Db::open_with_flags_and_vfs(":memory:", OpenFlags::default(), "vfs")?;
    let _ = Db::open_in_memory_with_flags(OpenFlags::default())?;
    let _ = Db::open_in_memory_with_flags_and_vfs(OpenFlags::default(), "vfs")?;
    let _ = unsafe { Db::from_handle(std::ptr::null_mut())? };
    let _ = unsafe { Db::from_handle_owned(std::ptr::null_mut())? };
    Ok(())
}
