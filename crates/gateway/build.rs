// `sqlx::migrate!` embeds the migrations at compile time, but on stable Rust
// it cannot tell Cargo to watch the directory: rebuild when it changes.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
