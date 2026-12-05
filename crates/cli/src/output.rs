//! stdout 的两种读者。
//!
//! 人直接看终端，排版越清楚越好；agent 是通过 shell 工具读管道输出的，按
//! token 计费——框线和行尾空格是纯开销，列间对齐留着（否则看不清哪列是哪列）。
//! 判定只放在这里，各命令别再自己 `is_terminal()` 一遍。

use comfy_table::{presets, ContentArrangement, Table};
use std::io::IsTerminal;

/// stdout 是不是真实终端：管道、重定向、agent 的 shell 都是 `false`。
pub fn for_humans() -> bool {
    std::io::stdout().is_terminal()
}

/// 打印一张表：终端里带框线，管道里只留对齐的列（行尾空格一并去掉）。
///
/// 两种情况都不去猜终端宽度：猜窄了会缩成一列一个字，比不对齐更难看。
pub fn print_table(table: &mut Table) {
    table.set_content_arrangement(ContentArrangement::Disabled);
    if for_humans() {
        println!("{table}");
        return;
    }
    table.load_preset(presets::NOTHING);
    for line in table.to_string().lines() {
        println!("{}", line.trim_end());
    }
}
