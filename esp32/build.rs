/// Runs on the computer before compiling: sets up the ESP-IDF build and bakes the
/// settings in .env (Wi-Fi, broker) into the firmware.
fn main() {
    embuild::espidf::sysenv::output();
    println!("cargo:rerun-if-changed=build.rs");
    for item in dotenvy::dotenv_iter().expect("missing .env") {
        let (k, v) = item.expect("invalid .env");
        println!("cargo:rustc-env={}={}", k, v);
    }
}
