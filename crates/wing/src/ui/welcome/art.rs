//! 飞行员海鸥。`.` 透明，`C` 为护目镜高光，`R` / `M` 为围巾与镜带，配色见 [`super::sprite::brand`]。
//! 待机的四帧共用脚下基线，飞行六帧共用画布，让双翼收展时身体只起伏一两个像素。

/// 待机：站姿 chibi 的标准姿势。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_IDLE: &[&str] = &[
    ".........OOO...OOOOOO.OOO....",
    "..........OWOOOKKKKKKOOOO....",
    ".......OOOOIWOKCWWCCBKKCCKO..",
    "........OIWWOKCWCCCBKKCWCKO..",
    ".......OIWWWKCCCCCBBKKCBBKO..",
    "......OIKKKKKBBBBBBKKKBBKO...",
    "......OIKRRRKKKKKKKWWKKKKO...",
    ".....OIIKKKKWWWWWWWWWWWWWO...",
    ".....OIIWWWWKWKWWWWWWKWKWO...",
    ".....OIIWWWWKKKWWWWWWKKKWO...",
    ".....OIIWWWWKKKWWWWWWKKKWO...",
    "......OIIWWPPWWWWKKKWWPPO....",
    "...OOOOOIIWWWWWWKYYYYKWWO....",
    "..ORRRRROOIIWWWWWKYYKIIO.....",
    ".ORRMMOORROOOOOOOOOOOOO......",
    ".OOO.OIIOBBIIIORRRRRRMO......",
    "....OIIOBBIWWWOMMMMMOIO......",
    "..OOOIOKBIWWIIOWWWWWWWO......",
    "...OBOKKBBIIOOWWWWWWWO.......",
    "....OOOOOOOOWWWWWWWIO........",
    ".......OOOYOOOOOYOOO.........",
    ".........OYYYO.OYYYO.........",
    ".........OOOOO.OOOOO.........",
];

/// [`PERCHED_IDLE`] 的列数。
pub const PERCHED_IDLE_COLS: usize = 29;
/// [`PERCHED_IDLE`] 的像素行数。
pub const PERCHED_IDLE_ROWS: usize = 23;
/// 待机：闭眼帧。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_BLINK: &[&str] = &[
    ".........OOO...OOOOOO.OOO....",
    "..........OWOOOKKKKKKOOOO....",
    ".......OOOOIWOKCWWCCBKKCCKO..",
    "........OIWWOKCWCCCBKKCWCKO..",
    ".......OIWWWKCCCCCBBKKCBBKO..",
    "......OIKKKKKBBBBBBKKKBBKO...",
    "......OIKRRRKKKKKKKWWKKKKO...",
    ".....OIIKKKKWWWWWWWWWWWWWO...",
    ".....OIIWWWWWWWWWWWWWWWWWO...",
    ".....OIIWWWWWWWWWWWWWWWWWO...",
    ".....OIIWWWWKKKWWWWWWKKKWO...",
    "......OIIWWPPWWWWKKKWWPPO....",
    "...OOOOOIIWWWWWWKYYYYKWWO....",
    "..ORRRRROOIIWWWWWKYYKIIO.....",
    ".ORRMMOORROOOOOOOOOOOOO......",
    ".OOO.OIIOBBIIIORRRRRRMO......",
    "....OIIOBBIWWWOMMMMMOIO......",
    "..OOOIOKBIWWIIOWWWWWWWO......",
    "...OBOKKBBIIOOWWWWWWWO.......",
    "....OOOOOOOOWWWWWWWIO........",
    ".......OOOYOOOOOYOOO.........",
    ".........OYYYO.OYYYO.........",
    ".........OOOOO.OOOOO.........",
];

/// [`PERCHED_BLINK`] 的列数。
pub const PERCHED_BLINK_COLS: usize = 29;
/// [`PERCHED_BLINK`] 的像素行数。
pub const PERCHED_BLINK_ROWS: usize = 23;
/// 待机：抖翅第 1 帧。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_FLUTTER1: &[&str] = &[
    ".........OOO...OOOOOO.OOO....",
    "..........OWOOOKKKKKKOOOO....",
    ".......OOOOIWOKCWWCCBKKCCKO..",
    "........OIWWOKCWCCCBKKCWCKO..",
    ".......OIWWWKCCCCCBBKKCBBKO..",
    "......OIKKKKKBBBBBBKKKBBKO...",
    "......OIKRRRKKKKKKKWWKKKKO...",
    ".....OIIKKKKWWWWWWWWWWWWWO...",
    ".....OIIWWWWKWKWWWWWWKWKWO...",
    ".....OIIWWWWKKKWWWWWWKKKWO...",
    ".....OIIWWWWKKKWWWWWWKKKWO...",
    ".OOOOOOIIWWPPWWWWKKKWWPPO....",
    ".OKKBBBOOOOWWWWWKYYYYKWWO....",
    "..OKKBBIIIIIOWWWWKYYKIIO.....",
    ".OROOBBIIWWWIOOOOOOOOOO......",
    ".OOOKBBIWWWWWORRRRRRRMO......",
    "....OOBBIIWWIOMMMMMMOIO......",
    "..OOOIOOBBIIOWWWWWWWWWO......",
    "...OBBIIOOOOWWWWWWWWWO.......",
    "....OOOIIIIWWWWWWWWIO........",
    ".......OOOYOOOOOYOOO.........",
    ".........OYYYO.OYYYO.........",
    ".........OOOOO.OOOOO.........",
];

/// [`PERCHED_FLUTTER1`] 的列数。
pub const PERCHED_FLUTTER1_COLS: usize = 29;
/// [`PERCHED_FLUTTER1`] 的像素行数。
pub const PERCHED_FLUTTER1_ROWS: usize = 23;
/// 待机：抖翅第 2 帧。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_FLUTTER2: &[&str] = &[
    ".........OOO...OOOOOO.OOO....",
    "..........OWOOOKKKKKKOOOO....",
    ".......OOOOIWOKCWWCCBKKCCKO..",
    "........OIWWOKCWCCCBKKCWCKO..",
    ".......OIWWWKCCCCCBBKKCBBKO..",
    ".OOO..OIKKKKKBBBBBBKKKBBKO...",
    ".OKKOOOIKRRRKKKKKKKWWKKKKO...",
    "..OKBBOOKKKKWWWWWWWWWWWWWO...",
    "..OKKBBIOOWWKWKWWWWWWKWKWO...",
    "...OKBBIIIOWKKKWWWWWWKKKWO...",
    "...OOBBIIIIOKKKWWWWWWKKKWO...",
    "...OKBBIIWIOPWWWWKKKWWPPO....",
    "...OOBBIIWWIOWWWKYYYYKWWO....",
    "..ORROBIIWWIOWWWWKYYKIIO.....",
    ".ORRMOBIWWWIOOOOOOOOOOO......",
    ".OOO.OOIIWWIORRRRRRRRMO......",
    "....OIIOIIIOMMMMMMMMOIO......",
    "..OOOIIIOOOWWWWWWWWWWWO......",
    "...OBBIIIIIWWWWWWWWWWO.......",
    "....OOOIIIIWWWWWWWWIO........",
    ".......OOOYOOOOOYOOO.........",
    ".........OYYYO.OYYYO.........",
    ".........OOOOO.OOOOO.........",
];

/// [`PERCHED_FLUTTER2`] 的列数。
pub const PERCHED_FLUTTER2_COLS: usize = 29;
/// [`PERCHED_FLUTTER2`] 的像素行数。
pub const PERCHED_FLUTTER2_ROWS: usize = 23;
/// 干活：扇翅循环第 0 帧（共 6，循环播放）。
///
/// 24 像素行 × 37 列（终端行数是布局的事，见 `super`）。
pub const FLY_0: &[&str] = &[
    ".....OOO.......OO....................",
    ".....OKKOO.....OBOO..................",
    "......OKKBOO...OBBBOO................",
    "......OKKBBIOO..OBBIIOO..............",
    ".......OKBBIIWOOOOOOIIIOOOOOO.OOOO...",
    ".......OOBBIIWWWOOOWOOOKKKKKKOKKKKO..",
    "........OKBIIWWWWWOWWKCCWWCCBKKCWCKO.",
    "........OKBBIWWWWWWOKCCWWCCCBKKCWBKO.",
    ".........OOBIIWWWWWWOCCCCCCBBKKCBBKO.",
    ".OOOOOO..OKBIIWWWWWWOBBBBBBBKOKBBKO..",
    "..ORRRROOOOBBIWWWWWWWOKKKKKKWWWKKKO..",
    ".ORRMMRRRRROBBIWWWWWWOWWWWWWWWWWWWO..",
    ".OOO..OMMMMMOOBIWWWWIOWWWWWKWKWWWWO..",
    ".......OOOOOOOOOIIIIOWWWWWWKKKWWKKK..",
    "....OOOOOOOIIIIOOOOOWWWWWPPKKKWKYYYYO",
    ".....OBBIIIIIWWWOIIIWWWWWWWWWWWWKYYO.",
    "......OKBBIIIIWWORRROOIIIIWWWWWWKKO..",
    "....OOKKBBBBIIIWWOMRRROOOOOOOOOOO....",
    "...OOOOOOOOOOIIIIIOOMRRRRRRRRRMO.....",
    "........OYYYYYOOOOOOOOOOOOOOOOO......",
    ".......OOOOOOOO......................",
    ".....................................",
    ".....................................",
    ".....................................",
];

/// [`FLY_0`] 的列数。
pub const FLY_0_COLS: usize = 37;
/// [`FLY_0`] 的像素行数。
pub const FLY_0_ROWS: usize = 24;
/// 干活：扇翅循环第 1 帧（共 6，循环播放）。
///
/// 24 像素行 × 37 列（终端行数是布局的事，见 `super`）。
pub const FLY_1: &[&str] = &[
    ".....................................",
    ".....................................",
    ".....................................",
    "..OOOOO........OO....................",
    "...OKKKOOOO....OBOOO...OOOOOO.OOOO...",
    "....OKKKBBBIOOOOBBOWOOOKKKKKKOKKKKO..",
    ".....OKKBBIIWWWOOOOWWKCCWWCCBKKCWCKO.",
    "....OOKKBBIIWWWWWOOIKCCWWCCCBKKCWBKO.",
    ".....OKKBBIIWWWWWWWOKCCCCCCBBKKCBBKO.",
    "......OOBBIIWWWWWWWWOBBBBBBBKOKBBKO..",
    ".OOOOOOKKBBIWWWWWWWWOKKKKKKKWWWKKKO..",
    "..ORRRROOBBIIWWWWWWWWOWWWWWWWWWWWWO..",
    ".ORRMMRRROBBIIWWWWWWIOWWWWWKWKWWWWO..",
    ".OOO..OMMMOOBIIIWWWIOWWWWWWKKKWWKKK..",
    "....OOOOOOOOOOIIIIIOWWWWWPPKKKWKYYYYO",
    ".....OBBIIIIIWOOOOOIWWWWWWWWWWWWKYYO.",
    "......OKBBIIIIWWORRROOIIIIWWWWWWKKO..",
    "....OOKKBBBBIIIWWOMRRROOOOOOOOOOO....",
    "...OOOOOOOOOOIIIIIOOMRRRRRRRRRMO.....",
    "........OYYYYYOOOOOOOOOOOOOOOOO......",
    ".......OOOOOOOO......................",
    ".....................................",
    ".....................................",
    ".....................................",
];

/// [`FLY_1`] 的列数。
pub const FLY_1_COLS: usize = 37;
/// [`FLY_1`] 的像素行数。
pub const FLY_1_ROWS: usize = 24;
/// 干活：扇翅循环第 2 帧（共 6，循环播放）。
///
/// 24 像素行 × 37 列（终端行数是布局的事，见 `super`）。
pub const FLY_2: &[&str] = &[
    ".....................................",
    ".....................................",
    ".....................................",
    ".................OOO...OOOOOO.OOOO...",
    "..................OWOOOKKKKKKOKKKKO..",
    "................OOOWWKCCWWCCBKKCWCKO.",
    ".................OIIKCCWWCCCBKKCWBKO.",
    ".................OWWKCCCCCCBBKKCBBKO.",
    "................OKKKKBBBBBBBKOKBBKO..",
    ".OOOOOO.........OKRRRKKKKKKKWWWKKKO..",
    "..ORRRROOOO.OOOOOOKKKWWWWWWWWWWWWWO..",
    ".ORRMMOOOOOOIIIIWWOOWWWWWWWKWKWWWWO..",
    ".OOOOOKKKBBIIWWWWWWWIWWWWWWKKKWWKKK..",
    "..OOKKKKBBIIWWWWWWWWIWWWWPPKKKWKYYYYO",
    "....OKKBBIIWWWWWWWWWOWWWWWWWWWWWKYYO.",
    "...OOKKBBIIWWWWWWWWIOOIIIIWWWWWWKKO..",
    "....OOKKBBIIWWWWWIOORROOOOOOOOOOO....",
    "...OOOOOKKBBIIIIIOOOMRRRRRRRRRMO.....",
    "........OOOOOOOOOOOOOOOOOOOOOOO......",
    ".......OOOOOOOO......................",
    ".....................................",
    ".....................................",
    ".....................................",
    ".....................................",
];

/// [`FLY_2`] 的列数。
pub const FLY_2_COLS: usize = 37;
/// [`FLY_2`] 的像素行数。
pub const FLY_2_ROWS: usize = 24;
/// 干活：扇翅循环第 3 帧（共 6，循环播放）。
///
/// 24 像素行 × 37 列（终端行数是布局的事，见 `super`）。
pub const FLY_3: &[&str] = &[
    ".....................................",
    ".....................................",
    ".................OOO...OOOOOO.OOOO...",
    "..................OWOOOKKKKKKOKKKKO..",
    "................OOOWWKCCWWCCBKKCWCKO.",
    ".................OIIKCCWWCCCBKKCWBKO.",
    ".................OWWKCCCCCCBBKKCBBKO.",
    ".OOOOOO.........OKKKKBBBBBBBKOKBBKO..",
    "..ORRRROOOO.....OKRRRKKKKKKKWWWKKKO..",
    ".ORRMMRRRRROOOOOIKKKKWWWWWWWWWWWWWO..",
    ".OOO..OMMMMMRRROIWWWWWWWWWWKWKWWWWO..",
    ".......OOOOOOOOOOOOOIWWWWWWKKKWWKKK..",
    "....OOOOOOOIIOOOWWWWIWWWWPPKKKWKYYYYO",
    ".....OBBIIIOOIWWWWWWOWWWWWWWWWWWKYYO.",
    "......OKBBOIIWWWWWWWOOIIIIWWWWWWKKO..",
    "....OOKKBOIIWWWWWWWWOROOOOOOOOOOO....",
    "...OOOOOOBIIWWWWWWWIORRRRRRRRRMO.....",
    ".......OBBIWWWWWWIIOOOOOOOOOOOO......",
    "......OKBBIIIWWIIOO..................",
    "......OKKBBIIIIBO....................",
    ".....OKKKBBBBBBO.....................",
    ".....OKOOOKKOOO......................",
    ".....OO..OOO.........................",
    ".....................................",
];

/// [`FLY_3`] 的列数。
pub const FLY_3_COLS: usize = 37;
/// [`FLY_3`] 的像素行数。
pub const FLY_3_ROWS: usize = 24;
/// 干活：扇翅循环第 4 帧（共 6，循环播放）。
///
/// 24 像素行 × 37 列（终端行数是布局的事，见 `super`）。
pub const FLY_4: &[&str] = &[
    ".....................................",
    ".....................................",
    ".................OOO...OOOOOO.OOOO...",
    "..................OWOOOKKKKKKOKKKKO..",
    "................OOOWWKCCWWCCBKKCWCKO.",
    ".................OIIKCCWWCCCBKKCWBKO.",
    ".OOOOOO..........OWWKCCCCCCBBKKCBBKO.",
    "..ORRRROOOO.....OKKKKBBBBBBBKOKBBKO..",
    ".ORRMMRRRRROOOOOOKRRRKKKKKKKWWWKKKO..",
    ".OOO..OMMMMMRRROIKKKKWWWWWWWWWWWWWO..",
    ".......OOOOOOOOOOOOOWWWWWWWKWKWWWWO..",
    "...........OOOOOIIIWIWWWWWWKKKWWKKK..",
    "....OOOOOOOOOIIWWWWWIWWWWPPKKKWKYYYYO",
    ".....OBBOOOIIIWWWWWWOWWWWWWWWWWWKYYO.",
    "......OOBBBIIWWWWWWWOOIIIIWWWWWWKKO..",
    "....OOOKKBBIIWWWWWWIOROOOOOOOOOOO....",
    "...OOOKKKBBIIWWWWWIOMRRRRRRRRRMO.....",
    ".....OOBKKBBIIIIIOOOOOOOOOOOOOO......",
    ".......OKKKBBBBOO....................",
    "......OOOKKOOOO......................",
    ".........OO..........................",
    ".....................................",
    ".....................................",
    ".....................................",
];

/// [`FLY_4`] 的列数。
pub const FLY_4_COLS: usize = 37;
/// [`FLY_4`] 的像素行数。
pub const FLY_4_ROWS: usize = 24;
/// 干活：扇翅循环第 5 帧（共 6，循环播放）。
///
/// 24 像素行 × 37 列（终端行数是布局的事，见 `super`）。
pub const FLY_5: &[&str] = &[
    ".....................................",
    ".....................................",
    ".....................................",
    ".................OOO...OOOOOO.OOOO...",
    "..................OWOOOKKKKKKOKKKKO..",
    "................OOOWWKCCWWCCBKKCWCKO.",
    "....OOOOOOO....OOOIIKCCWWCCCBKKCWBKO.",
    ".OOOOOKKKBBBOOOOBOWWKCCCCCCBBKKCBBKO.",
    "..ORRROKKBBBIIIIOOOKKBBBBBBBKOKBBKO..",
    ".ORRMMROKKBBIIWWWWWORKKKKKKKWWWKKKO..",
    ".OOO..OOKKBBIIWWWWWWOWWWWWWWWWWWWWO..",
    ".......OOKKBBIWWWWWWWOWWWWWKWKWWWWO..",
    ".........OKBBIIWWWWWWOWWWWWKKKWWKKK..",
    "....OOOOOOOOBIIWWWWWIOWWWPPKKKWKYYYYO",
    ".....OBBIIIIOOBIIIIIOWWWWWWWWWWWKYYO.",
    "......OKBBIIIIOOOOOOOOIIIIWWWWWWKKO..",
    "....OOKKBBBBIIIWWOMRRROOOOOOOOOOO....",
    "...OOOOOOOOOOIIIIIOOMRRRRRRRRRMO.....",
    "........OYYYYYOOOOOOOOOOOOOOOOO......",
    ".......OOOOOOOO......................",
    ".....................................",
    ".....................................",
    ".....................................",
    ".....................................",
];

/// [`FLY_5`] 的列数。
pub const FLY_5_COLS: usize = 37;
/// [`FLY_5`] 的像素行数。
pub const FLY_5_ROWS: usize = 24;
// 字标每个字符占半列、半行。P 是提示符，w/i/n/g 标记各字母的显现顺序。
pub(super) const WORDMARK_WIDE: [&str; 10] = [
    "..................................................................",
    "..................................iii.............................",
    "PPPPPP............................................................",
    "..PPPPPP........ww........www..iiiiii.......nnnnnnnn.....ggggg.ggg",
    "....PPPPPP......www.......ww......iii......nnnnn.nnnn...gggg..gggg",
    "......PPPP.......ww..www.www......iii......nnnn...nnn...ggg....ggg",
    "....PPPPPP.......wwwww.wwwww......iii......nnnn...nnn...ggg...gggg",
    "..PPPPPP..........www..wwww...iiiiiiiiiii..nnnn...nnn....ggggggggg",
    "PPPPPP.........................................................ggg",
    ".........................................................gggggggg.",
];
pub(super) const WORDMARK_COMPACT: [&str; 6] = [
    "PPPP......................ii.......................",
    "..PPPP......ww......ww..........nnn.nnnn...gggggggg",
    "....PPPP.....ww.ww.ww...iiii....nnnn...nn.gg.....gg",
    "..PPPP.......wwwwwwww.....ii....nnn....nn..gggggggg",
    "PPPP.........www..www...iiiiii..nnn....nn........gg",
    "...........................................ggggggg.",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// 每帧的尺寸声明必须与像素数据一致：常量不给编译期校验，改画时不跟着改
    /// 也不会红 —— 这条测试就是那把锁。
    #[test]
    fn frames_match_their_declared_size() {
        let frames: [(&[&str], usize, usize, &str); 10] = [
            (
                PERCHED_IDLE,
                PERCHED_IDLE_COLS,
                PERCHED_IDLE_ROWS,
                "PERCHED_IDLE",
            ),
            (
                PERCHED_BLINK,
                PERCHED_BLINK_COLS,
                PERCHED_BLINK_ROWS,
                "PERCHED_BLINK",
            ),
            (
                PERCHED_FLUTTER1,
                PERCHED_FLUTTER1_COLS,
                PERCHED_FLUTTER1_ROWS,
                "PERCHED_FLUTTER1",
            ),
            (
                PERCHED_FLUTTER2,
                PERCHED_FLUTTER2_COLS,
                PERCHED_FLUTTER2_ROWS,
                "PERCHED_FLUTTER2",
            ),
            (FLY_0, FLY_0_COLS, FLY_0_ROWS, "FLY_0"),
            (FLY_1, FLY_1_COLS, FLY_1_ROWS, "FLY_1"),
            (FLY_2, FLY_2_COLS, FLY_2_ROWS, "FLY_2"),
            (FLY_3, FLY_3_COLS, FLY_3_ROWS, "FLY_3"),
            (FLY_4, FLY_4_COLS, FLY_4_ROWS, "FLY_4"),
            (FLY_5, FLY_5_COLS, FLY_5_ROWS, "FLY_5"),
        ];
        for (frame, cols, rows, name) in frames {
            assert_eq!(frame.len(), rows, "{name}: 像素行数");
            for (index, row) in frame.iter().enumerate() {
                assert_eq!(
                    row.chars().count(),
                    cols,
                    "{name} 第 {index} 行的列数：{row:?}"
                );
            }
        }
    }

    #[test]
    fn blinking_closes_only_the_eyes() {
        for (y, (open, closed)) in PERCHED_IDLE.iter().zip(PERCHED_BLINK).enumerate() {
            if y == 8 || y == 9 {
                let eyes = if y == 8 { "KWK" } else { "KKK" };
                for x in [12, 21] {
                    assert_eq!(&open[x..x + 3], eyes);
                }
                assert_eq!(*closed, open.replace(eyes, "WWW"));
            } else {
                assert_eq!(open, closed, "眨眼时第 {y} 行不应移动");
            }
        }
    }

    #[test]
    fn flight_tracks_the_wing_stroke_and_face_height() {
        // x=10 处蓝色翼缘扫过的高度，与脸颊的轻微起伏分开检查。
        let frames = [FLY_0, FLY_1, FLY_2, FLY_3, FLY_4, FLY_5];
        let wing = frames.map(|grid| {
            grid.iter()
                .position(|row| row.as_bytes()[10] == b'B')
                .unwrap()
        });
        let cheek = frames.map(|grid| grid.iter().position(|row| row.contains("PP")).unwrap());
        assert_eq!(wing, [3, 5, 12, 19, 14, 7]);
        assert_eq!(cheek, [14, 14, 13, 12, 12, 13]);
    }

    #[test]
    fn wordmark_grids_match_their_pixel_dimensions_and_alphabet() {
        let sizes: [(&[&str], usize, &str); 2] = [
            (&WORDMARK_WIDE, 66, "wide"),
            (&WORDMARK_COMPACT, 51, "compact"),
        ];
        for (grid, cols, size) in sizes {
            for (row, pixels) in grid.iter().enumerate() {
                assert_eq!(pixels.len(), cols, "{size} wordmark row {row}");
                assert!(
                    pixels.bytes().all(|byte| b".Pwing".contains(&byte)),
                    "{size} wordmark row {row}: {pixels}"
                );
            }
        }
    }
}
