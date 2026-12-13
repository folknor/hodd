#[allow(
    clippy::disallowed_macros,
    reason = "stdout carries Cargo build directives"
)]
fn main() -> Result<(), std::env::VarError> {
    const INPUT: &str = "BUILD_HODD_SOURCE_IDENTITY";
    println!("cargo::rerun-if-env-changed={INPUT}");
    match std::env::var(INPUT) {
        Ok(identity) => {
            assert!(
                identity.len() == 64
                    && identity
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')),
                "{INPUT} must be a lowercase SHA-256 digest"
            );
            println!("cargo::rustc-env=HODD_GREETING_IDENTITY=source:{identity}");
        }
        Err(std::env::VarError::NotPresent) => {
            println!("cargo::rustc-env=HODD_GREETING_IDENTITY=");
        }
        Err(error) => return Err(error),
    }
    Ok(())
}
