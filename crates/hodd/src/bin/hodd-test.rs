//! `hodd-test`, the end-to-end and benchmark driver: `hodd` plus the
//! environment-selected test seams. Never distributed.

#![deny(unsafe_code)]

fn main() -> std::process::ExitCode {
    hodd::main(hodd::Binary::Driver)
}
