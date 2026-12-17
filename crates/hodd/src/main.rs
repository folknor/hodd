//! `hodd`, the shipped binary. The program is the `hodd` library.

#![deny(unsafe_code)]

fn main() -> std::process::ExitCode {
    hodd::main(hodd::Binary::Shipped)
}
