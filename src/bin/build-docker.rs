fn main() {
    match verified_programs_api::build::docker::proxy_main() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("build Docker helper: {error}");
            std::process::exit(125);
        }
    }
}
