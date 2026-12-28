fn main() {
    embuild::espidf::sysenv::output();
    println!("cargo:rerun-if-changed=build.rs");
    for item in dotenvy::dotenv_iter().expect("missing .env") {
        let (k, v) = item.expect("invalid .env");
        println!("cargo:rustc-env={}={}", k, v);
    }
}
