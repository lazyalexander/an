// Negative fixture for bypassing the typed grant storage adapter.
fn load(db: &Connection, id: &str) {
    get(db, "provenance_grant", id);
}
