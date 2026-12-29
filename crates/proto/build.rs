fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = "../../proto";
    let file = format!("{root}/airlink/node/v1/node.proto");
    println!("cargo:rerun-if-changed={file}");
    let set = protox::compile([&file], [root])?;
    prost_build::Config::new().compile_fds(set)?;
    Ok(())
}
