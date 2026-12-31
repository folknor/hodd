//! `hodd`, the shipped binary. The program is the `hodd` library.

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::expect_used))]

fn main() -> std::process::ExitCode {
    hodd::main(hodd::Binary::Shipped)
}
