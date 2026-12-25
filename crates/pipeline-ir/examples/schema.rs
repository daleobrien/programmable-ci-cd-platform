//! Prints the JSON Schema: `cargo run -p pipeline-ir --example schema`.

fn main() {
    println!("{:#}", pipeline_ir::schema());
}
