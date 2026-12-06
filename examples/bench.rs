//! Prints the leak test bench score: cargo run --example bench
fn main() {
    let out: Vec<_> = snifrig::bench::scenarios().iter().map(snifrig::bench::run).collect();
    print!("{}", snifrig::bench::table(&out));
}
