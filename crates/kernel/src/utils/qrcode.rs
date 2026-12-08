//! 二维码渲染：终端 Unicode 方块（CLI 直接扫屏）与 PNG（聊天窗口里贴图扫）。
//!
//! 两个调用点：`yomi channel connect`（两条平台都用）与微信扫码登录的测试。
//! 编码库是 `qrcode`（随 `weixin` feature 编译）——只在连接通道时用到，
//! 不值得进默认依赖。

use crate::types::{KernelError, Result};

/// 终端里的二维码（两格宽一块的 Unicode 方块）。终端不方便对屏扫时，
/// 把同一个链接渲染成 PNG 贴到别处。
pub fn render_terminal(text: &str) -> Result<String> {
    let code = qrcode::QrCode::new(text.as_bytes())
        .map_err(|e| KernelError::Tool(format!("二维码编码失败：{e}")))?;
    Ok(code
        .render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .build())
}

/// PNG 字节（`module_px` 是每个模块的像素边长，8 大约 300px 见方）。
pub fn render_png(text: &str, module_px: u32) -> Result<Vec<u8>> {
    let code = qrcode::QrCode::new(text.as_bytes())
        .map_err(|e| KernelError::Tool(format!("二维码编码失败：{e}")))?;
    let colors = code.to_colors();
    let modules = code.width() as u32;
    let scale = module_px.max(1);
    let quiet = 4 * scale;
    let side = modules * scale + quiet * 2;
    let mut img = image::GrayImage::from_pixel(side, side, image::Luma([255u8]));
    for (i, color) in colors.iter().enumerate() {
        if *color != qrcode::Color::Dark {
            continue;
        }
        let x = quiet + (i as u32 % modules) * scale;
        let y = quiet + (i as u32 / modules) * scale;
        for dy in 0..scale {
            for dx in 0..scale {
                img.put_pixel(x + dx, y + dy, image::Luma([0u8]));
            }
        }
    }
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|e| KernelError::Tool(format!("PNG 编码失败：{e}")))?;
    Ok(out)
}

#[cfg(test)]
#[path = "qrcode_test.rs"]
mod tests;
