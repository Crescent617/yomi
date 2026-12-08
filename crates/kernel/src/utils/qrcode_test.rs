//! 二维码渲染：两种形态都能出东西，PNG 带正确魔数。

use super::*;

const URL: &str = "https://liteapp.weixin.qq.com/q/7GiQu1?qrcode=abc&bot_type=3";

#[test]
fn terminal_rendering_is_multi_line() {
    let terminal = render_terminal(URL).expect("terminal render");
    assert!(terminal.lines().count() > 5, "二维码应该有多行");
    assert!(!terminal.trim().is_empty());
}

#[test]
fn png_rendering_has_the_png_magic() {
    let png = render_png(URL, 4).expect("png render");
    assert_eq!(&png[..4], &[0x89, b'P', b'N', b'G']);
    assert!(png.len() > 200);
}

#[test]
fn an_oversized_payload_errors_instead_of_producing_a_broken_code() {
    // 塞不进二维码的内容必须报错，别给一张扫不出来的图。
    let too_long = "a".repeat(5000);
    assert!(render_terminal(&too_long).is_err());
    assert!(render_png(&too_long, 4).is_err());
}
