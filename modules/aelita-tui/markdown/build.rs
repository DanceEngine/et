//! 构建时合并并编译语法定义。
// 本文件由 Aelita 从上游终端组件移植并修改，来源与许可见工作区 NOTICE。

use std::env;
use std::path::Path;

use syntect::dumps::dump_to_uncompressed_file;
use syntect::parsing::SyntaxDefinition;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=assets/Swift.sublime-syntax");
    // 预编译扩展语法库，首帧只需反序列化。
    let swift =
        SyntaxDefinition::load_from_str(include_str!("assets/Swift.sublime-syntax"), true, None)?;
    let mut builder = two_face::syntax::extra_newlines().into_builder();
    builder.add(swift);
    let set = builder.build();
    dump_to_uncompressed_file(&set, Path::new(&env::var("OUT_DIR")?).join("syntaxes.bin"))?;
    Ok(())
}
