//! The pointer the display draws while a window manager runs: windows no
//! longer fill the screen, so no client can draw it for the others.

use libdraw::Canvas;

pub const WIDTH: i32 = 12;
pub const HEIGHT: i32 = 19;

/// `#` outline, `.` fill, space transparent. The hot spot is the top-left
/// pixel.
const SHAPE: [&[u8; 12]; 19] = [
    b"#           ",
    b"##          ",
    b"#.#         ",
    b"#..#        ",
    b"#...#       ",
    b"#....#      ",
    b"#.....#     ",
    b"#......#    ",
    b"#.......#   ",
    b"#........#  ",
    b"#.........# ",
    b"#......#####",
    b"#...#..#    ",
    b"#..# #..#   ",
    b"#.#  #..#   ",
    b"##    #..#  ",
    b"#     #..#  ",
    b"       #..# ",
    b"       ###  ",
];

/// Draw the pointer with its hot spot at `x`, `y`, clipped to the canvas.
pub fn draw(canvas: &mut Canvas, x: i32, y: i32) {
    for (row, line) in SHAPE.iter().enumerate() {
        for (col, &cell) in line.iter().enumerate() {
            let color = match cell {
                b'#' => 0x000000,
                b'.' => 0xffffff,
                _ => continue,
            };
            let (px, py) = (x + col as i32, y + row as i32);
            if px >= 0 && py >= 0 {
                canvas.put_pixel(px as u32, py as u32, color);
            }
        }
    }
}
