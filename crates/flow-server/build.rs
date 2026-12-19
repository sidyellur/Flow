fn main() {
    // sqlx::migrate! tracks known files. Also rebuild when a new migration
    // appears in the directory without a corresponding Rust source edit.
    println!("cargo:rerun-if-changed=../../migrations");
}
