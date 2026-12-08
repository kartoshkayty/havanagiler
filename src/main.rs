mod keyboard;
mod pointer;

use anyhow::{Context, Result, bail};
use rustix::time::{ClockId, clock_gettime};
use std::env;

// Offsets and dimensions in logical pixels, from the desktop's top-left corner.
const X: i32 = 0;
const Y: i32 = 836;
const WIDTH: i32 = 244;
const HEIGHT: i32 = 244;
const KEYBIND: &str = "F2";
const SCALE: f64 = 0.90; // 1.0 is the largest star that fits in the region.

const _: () = {
    assert!(X >= 0 && Y >= 0);
    assert!(WIDTH > 1 && HEIGHT > 1);
    assert!(SCALE > 0.0 && SCALE <= 1.0);
};

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

const AREA: Rect = Rect {
    x: X,
    y: Y,
    width: WIDTH,
    height: HEIGHT,
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    x: f64,
    y: f64,
}

type Stroke = [Point; 4];

fn timestamp_ms() -> u32 {
    let ts = clock_gettime(ClockId::Monotonic);
    (ts.tv_sec as u32)
        .wrapping_mul(1000)
        .wrapping_add((ts.tv_nsec / 1_000_000) as u32)
}

fn star(area: Rect, scale: f64) -> [Stroke; 2] {
    let half_width = f64::from(area.width - 1) / 2.0;
    let half_height = f64::from(area.height - 1) / 2.0;
    let cx = f64::from(area.x) + half_width;
    let cy = f64::from(area.y) + half_height;

    // The outer points form a regular hexagon; each triangle uses alternate points.
    let cos_30 = 3.0_f64.sqrt() / 2.0;
    let radius = half_height.min(half_width / cos_30) * scale;
    let dx = radius * cos_30;
    let point = |x, y| Point {
        x: cx + x,
        y: cy + y,
    };
    let top = point(0.0, -radius);
    let bottom = point(0.0, radius);
    [
        [top, point(dx, radius / 2.0), point(-dx, radius / 2.0), top],
        [
            bottom,
            point(-dx, -radius / 2.0),
            point(dx, -radius / 2.0),
            bottom,
        ],
    ]
}

fn lua_string(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    )
}

fn lua_bind(exe: &str) -> String {
    // Quote for the shell first, then make that command a Lua string literal.
    let command = format!("'{}'", exe.replace('\'', "'\\''"));
    format!(
        "hl.bind({}, hl.dsp.exec_cmd({}))",
        lua_string(KEYBIND),
        lua_string(&command)
    )
}

fn run() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => pointer::run(AREA, Some(&star(AREA, SCALE))),
        [arg] if arg == "--check" => pointer::run(AREA, None),
        [arg] if arg == "--print-bind" => {
            let exe = env::current_exe().context("cannot locate the executable")?;
            println!(
                "{}",
                lua_bind(exe.to_str().context("executable path is not UTF-8")?)
            );
            Ok(())
        }
        [arg] if arg == "--help" || arg == "-h" => {
            println!(
                "havanagiler              Draw a Star of David with Ctrl + left mouse button\n\
                      havanagiler --check      Check Wayland and the region without sending input\n\
                      havanagiler --print-bind Print the Hyprland Lua bind for {KEYBIND}"
            );
            Ok(())
        }
        _ => bail!("usage: havanagiler [--check | --print-bind | --help]"),
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("havanagiler: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn star_has_two_closed_equilateral_triangles_inside_the_region() {
        for area in [AREA, Rect { width: 91, ..AREA }] {
            for stroke in star(area, 1.0) {
                assert_eq!(stroke[0], stroke[3]);
                let length = |p: Point, q: Point| (p.x - q.x).hypot(p.y - q.y);
                let side = length(stroke[0], stroke[1]);
                assert!(side > 0.0);
                for edge in stroke.windows(2) {
                    assert!((length(edge[0], edge[1]) - side).abs() < 1e-9);
                }
                for p in stroke {
                    assert!((area.x..area.x + area.width).contains(&(p.x.round() as i32)));
                    assert!((area.y..area.y + area.height).contains(&(p.y.round() as i32)));
                }
            }
        }
    }

    #[test]
    fn scale_changes_size_not_center() {
        let [up, down] = star(AREA, SCALE);
        let [full_up, full_down] = star(AREA, 1.0);
        let center_y = |up: Stroke, down: Stroke| (up[0].y + down[0].y) / 2.0;
        assert_eq!(center_y(up, down), center_y(full_up, full_down));
        let actual_scale = (down[0].y - up[0].y) / (full_down[0].y - full_up[0].y);
        assert!((actual_scale - SCALE).abs() < 1e-9);
    }

    #[test]
    fn bind_quotes_a_path_for_lua_and_shell() {
        let bind = lua_bind("/some path/with'\"quotes/havanagiler");
        assert_eq!(
            bind,
            format!(
                r#"hl.bind("{KEYBIND}", hl.dsp.exec_cmd("'/some path/with'\\''\"quotes/havanagiler'"))"#
            )
        );
    }
}
