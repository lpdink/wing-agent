//! 幼燕 Ember。`.` 透明，`A` 为主题色翼斑，`R` 为红喉，其他羽色见 [`super::sprite::brand`]。
//! 待机的四帧共用脚下基线，飞行六帧共用画布，让双翼收展时身体只起伏一两个像素。

/// 待机：站姿 chibi 的标准姿势。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_IDLE: &[&str] = &[
    ".......OOOOO.................",
    "........OSGSSOOOOOOOOO.......",
    ".........ODSSSSOOGGSSSOO.....",
    "..........ODDSGGSSSSSDDDO....",
    "..........ODSGSSDDDHHHDDDO...",
    ".........ODSSDDDDDHEEEHDDO...",
    ".........OSDDDDDDHHEEHEHDO...",
    "........OSDDDDDDDHHEEEEHDO...",
    "........ODDDDDDDDDHHHHDDDBBB.",
    "........ODDDDDDDDDDRRRRRBBBBB",
    "........ODDDDDDDWWRRRRRRMMEO.",
    "......OOOOSSDDDWWRRRRRRRMO...",
    "....OOSGAGSSSDDWWMRRRRMHHO...",
    ".....ODDDDSSSSDDWWWWWHHHHO...",
    "......OSDSDSDDDDSGWWWWWWHO...",
    "......OEDDDDDSSGGWWWWWWWO....",
    ".....ODSSEEEEDGGGWWWWWWO.....",
    "...OOSSDDEEEEDGGGGWWWWO......",
    ".OOSDDDOODDDDDDGGGGGOO.......",
    ".OOO..OSDDOOOOOOOOOO.........",
    ".....OSDOO...OBB..OBB........",
    "...OSDOO.....OBBB.OBBB.......",
    ".OOO.........OOOO.OOOO.......",
];

/// [`PERCHED_IDLE`] 的列数。
pub const PERCHED_IDLE_COLS: usize = 29;
/// [`PERCHED_IDLE`] 的像素行数。
pub const PERCHED_IDLE_ROWS: usize = 23;
/// 待机：闭眼帧。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_BLINK: &[&str] = &[
    ".......OOOOO.................",
    "........OSGSSOOOOOOOOO.......",
    ".........ODSSSSOOGGSSSOO.....",
    "..........ODDSGGSSSSSDDDO....",
    "..........ODSGSSDDDDDDDDDO...",
    ".........ODSSDDDDDDDDDDDDO...",
    ".........OSDDDDDDDDDDDDDDO...",
    "........OSDDDDDDDDDHHHHDDO...",
    "........ODDDDDDDDDHDDDDHDBBB.",
    "........ODDDDDDDDDDRRRRRBBBBB",
    "........ODDDDDDDWWRRRRRRMMEO.",
    "......OOOOSSDDDWWRRRRRRRMO...",
    "....OOSGAGSSSDDWWMRRRRMHHO...",
    ".....ODDDDSSSSDDWWWWWHHHHO...",
    "......OSDSDSDDDDSGWWWWWWHO...",
    "......OEDDDDDSSGGWWWWWWWO....",
    ".....ODSSEEEEDGGGWWWWWWO.....",
    "...OOSSDDEEEEDGGGGWWWWO......",
    ".OOSDDDOODDDDDDGGGGGOO.......",
    ".OOO..OSDDOOOOOOOOOO.........",
    ".....OSDOO...OBB..OBB........",
    "...OSDOO.....OBBB.OBBB.......",
    ".OOO.........OOOO.OOOO.......",
];

/// [`PERCHED_BLINK`] 的列数。
pub const PERCHED_BLINK_COLS: usize = 29;
/// [`PERCHED_BLINK`] 的像素行数。
pub const PERCHED_BLINK_ROWS: usize = 23;
/// 待机：抖翅第 1 帧。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_FLUTTER1: &[&str] = &[
    ".......OOOOO.................",
    "........OSGSSOOOOOOOOO.......",
    ".........ODSSSSOOGGSSSOO.....",
    "..........ODDSGGSSSSSDDDO....",
    "..........ODSGSSDDDHHHDDDO...",
    ".........ODSSDDDDDHEEEHDDO...",
    ".........OSDDDDDDHHEEHEHDO...",
    "........OSDDDDDDDHHEEEEHDO...",
    "........ODDDDDDDDDHHHHDDDBBB.",
    ".....OOOOOODDDDDDDDRRRRRBBBBB",
    "...OOSGSSSSOODDDWWRRRRRRMMEO.",
    "....ODSAGGSSSDOWWRRRRRRRMO...",
    ".....ODDSSSSSDDOWMRRRRMHHO...",
    ".......ODGSDDDDDSWWWWHHHHO...",
    ".......ODDSSDDSSEGWWWWWWHO...",
    "......OEDDSSSSEEGWWWWWWWO....",
    ".....ODSSEEEEDGGGWWWWWWO.....",
    "...OOSSDDEEEEDGGGGWWWWO......",
    ".OOSDDDOODDDDDDGGGGGOO.......",
    ".OOO..OSDDOOOOOOOOOO.........",
    ".....OSDOO...OBB..OBB........",
    "...OSDOO.....OBBB.OBBB.......",
    ".OOO.........OOOO.OOOO.......",
];

/// [`PERCHED_FLUTTER1`] 的列数。
pub const PERCHED_FLUTTER1_COLS: usize = 29;
/// [`PERCHED_FLUTTER1`] 的像素行数。
pub const PERCHED_FLUTTER1_ROWS: usize = 23;
/// 待机：抖翅第 2 帧。
///
/// 23 像素行 × 29 列（终端行数是布局的事，见 `super`）。
pub const PERCHED_FLUTTER2: &[&str] = &[
    ".......OOOOO.................",
    "........OSGSSOOOOOOOOO.......",
    ".........ODSSSSOOGGSSSOO.....",
    "..........ODDSGGSSSSSDDDO....",
    ".OOO......ODSGSSDDDHHHDDDO...",
    "..OGOO...ODSSDDDDDHEEEHDDO...",
    "...OSGOO.OSDDDDDDHHEEHEHDO...",
    "....OSGSOODDDDDDDHHEEEEHDO...",
    "....ODSAGGSOODDDDDHHHHDDDBBB.",
    ".....ODDSSSSSODDDDDRRRRRBBBBB",
    ".....OSGDDSSSDODWWRRRRRRMMEO.",
    "......ODSSDDDSDOWRRRRRRRMO...",
    ".......OEDSSDDDDSMRRRRMHHO...",
    ".......OEDDSSDDDSWWWWHHHHO...",
    ".......OEDDDSSSESGWWWWWWHO...",
    "......ODEEEEEEEGGWWWWWWWO....",
    ".....ODSSEEEEDGGGWWWWWWO.....",
    "...OOSSDDEEEEDGGGGWWWWO......",
    ".OOSDDDOODDDDDDGGGGGOO.......",
    ".OOO..OSDDOOOOOOOOOO.........",
    ".....OSDOO...OBB..OBB........",
    "...OSDOO.....OBBB.OBBB.......",
    ".OOO.........OOOO.OOOO.......",
];

/// [`PERCHED_FLUTTER2`] 的列数。
pub const PERCHED_FLUTTER2_COLS: usize = 29;
/// [`PERCHED_FLUTTER2`] 的像素行数。
pub const PERCHED_FLUTTER2_ROWS: usize = 23;
/// 干活：扇翅循环第 0 帧（共 6，循环播放）。
///
/// 24 像素行 × 37 列（终端行数是布局的事，见 `super`）。
pub const FLY_0: &[&str] = &[
    "..........OOOO.......................",
    "...........OSGOO.OOO.................",
    "............OSAGOOOSO................",
    "............ODSGSSOODO...............",
    ".............ODSGSSOOSO..............",
    ".............ODDSGSSODSO.............",
    "..............OSDSGSSODO.............",
    "...............OSDSSSDED..OOOOO......",
    "...............ODDDSSSDOOOGGSSSOO....",
    "................OSDDSDDDDGDDDHHHDO...",
    ".................ODDDDDDDDDDHEHEHO...",
    "..................EDDDDDSDDDHEEEHOBB.",
    "...............OOOSEDDDSGDDDDHHHBBBBB",
    "............OOOSSDDDDDDDDWWRRRRRMMO..",
    "........OOOOSSDDDDDDDDDDGWWRRRRRMO...",
    "....OOOOSSDDDDDDDDDDDGGWWWWMRRRMO....",
    "OOOOSSDDDDDDDDDDDGGGWWWWWWWWWWOO.....",
    "OOOOOOOOOOSDDDDGGWWWWWWWWWWOOO.......",
    ".........OSDDGGGWWWWWWWOOOO..........",
    ".......OSDDDOOOOOOOOOOO..............",
    ".....OSDDOO..........................",
    "...OSDOOO............................",
    ".OOO.................................",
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
    ".............OOOO....................",
    "....OOOOOO.....OSSOO.................",
    "......OSGGSOOO...OSSOO...............",
    "........OSAGGSSOOOODDSO..............",
    ".........ODSSSGGSOOODDSO.............",
    "..........ODDDSSSSSOODDO..OOOOO......",
    "............OSDSDDSSSOEDOOGGSSSOO....",
    ".............ODDSSDDSSDOSGDDDHHHDO...",
    "...............ODDDDSSDDODDDHEHEHO...",
    "................OEEDDDDSDDDDHEEEHOBB.",
    "...............OOOEEEDSSGDDDDHHHBBBBB",
    "............OOOSSDDDDDDDDWWRRRRRMMO..",
    "........OOOOSSDDDDDDDDDDGWWRRRRRMO...",
    "....OOOOSSDDDDDDDDDDDGGWWWWMRRRMO....",
    "OOOOSSDDDDDDDDDDDGGGWWWWWWWWWWOO.....",
    "OOOOOOOOOOSDDDDGGWWWWWWWWWWOOO.......",
    ".........OSDDGGGWWWWWWWOOOO..........",
    ".......OSDDDOOOOOOOOOOO..............",
    ".....OSDDOO..........................",
    "...OSDOOO............................",
    ".OOO.................................",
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
    ".........OOOOOO......................",
    "...........OGSSOOOO..................",
    ".............ODSSSSOO................",
    "...............ODSDSDOO...OOOOO......",
    "................ODDDSDDOOOGGSSSOO....",
    ".................ODDDDDOSGDDDHHHDO...",
    "...............OOOOSSSSDDDDDHEHEHO...",
    "............OOSSSSDDDDDDODDDHEEEHOBB.",
    "..........OOSSDDDDDDDSDSODDDDHHHBBBBB",
    "........OOSGGGGSSSSDDDSSOWWRRRRRMMO..",
    "......OOSGAASSSSDDDDSSDOGWWRRRRRMO...",
    "....OOSSSDDDDDDSSSSDEEOWWWWMRRRMO....",
    "OOOOOOOOOOOOOOOEEEEEOWWWWWWWWWOO.....",
    "OOOOOOOOOOSDDDDGGWWWWWWWWWWOOO.......",
    ".........OSDDGGGWWWWWWWOOOO..........",
    ".......OSDDDOOOOOOOOOOO..............",
    ".....OSDDOO..........................",
    "...OSDOOO............................",
    ".OOO.................................",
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
    "......OOOOOOO........................",
    "........OSGGSSOOOO...................",
    "..........ODSSSSSSOO.................",
    "............ODDDSSSSO................",
    ".............OSDDSSSSO...............",
    "...............ODDDSSSO...OOOOO......",
    "................OSDDDSDOOOGGSSSOO....",
    ".................ODDDSDOSGDDDHHHDO...",
    "...................ODEEDDDDDHEHEHO...",
    "..................OOESSDDDDDHEEEHOBB.",
    "...............OOOSSDDSSDDDDDHHHBBBBB",
    "............OOOSSDDDSSSDDOWRRRRRMMO..",
    "........OOOOSSDDDEDDDDDSSOWRRRRRMO...",
    "....OOOOSSDDDDDDEDDDSSSDSOWMRRRMO....",
    "OOOOSSDDDDDDDDDDEDSSDDDSGOWWWWOO.....",
    "OOOOOOOOOOSDDDDGEDDDDDSGOWWOOO.......",
    ".........OSDDGGODDSDDSGGOOO..........",
    ".......OSDDDOOOODSDSAGGO.............",
    ".....OSDDOO...ODDDSGGOO..............",
    "...OSDOOO....ODDSGGOO................",
    ".OOO........ODDSGOO..................",
    "...........ODSGOO....................",
    "..........ODSOO......................",
    ".........OOOO........................",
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
    "..........OOOOOO.....................",
    "............OGSSOOO..................",
    "..............ODSSSOO................",
    "...............ODDSSSO...............",
    "................ODDSSSO..............",
    ".................ODDDSDO..OOOOO......",
    "..................ODDSDOOOGGSSSOO....",
    "...................ODDDESGDDDHHHDO...",
    "....................OEEDDDDDHEHEHO...",
    "..................OOOSSDDDDDHEEEHOBB.",
    "...............OOODDSSDDDDDDDHHHBBBBB",
    "............OOOSDDDDDDDGOWWRRRRRMMO..",
    "........OOOOSSDDDSSSSDSGOWWRRRRRMO...",
    "....OOOOSSDDDDEDDDDSDSSGOWWMRRRMO....",
    "OOOOSSDDDDDDDEDDDSDDSGGOWWWWWWOO.....",
    "OOOOOOOOOOSDEDSSDDDAGGOWWWWOOO.......",
    ".........OSODDDDSSGGOOWOOOO..........",
    ".......OSOODDSSGGOOOOOO..............",
    ".....OSOOSSSGGOOO....................",
    "...OSOOOOOOOOO.......................",
    ".OOO.................................",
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
    "...............OOOO..................",
    ".................OGOO................",
    "..................OSDOO..............",
    "......OOOOOO.......ODDSO.............",
    "........OSSGSSOOO...ODDO..OOOOO......",
    ".........OOSAGGSSOOOOODOOOGGSSSOO....",
    "...........ODSDSGGSSOODOSGDDDHHHDO...",
    "............ODDSDSSSSOODDDDDHEHEHO...",
    ".............ODDDDDSSSDODDDDHEEEHOBB.",
    "..............OODSDDDSSDODDDDHHHBBBBB",
    "............OOOSOEDDDDSSSWWRRRRRMMO..",
    "........OOOOSSDDDDEEEDDSSWWRRRRRMO...",
    "....OOOOSSDDDDDDDDDDDGGWWWWMRRRMO....",
    "OOOOSSDDDDDDDDDDDGGGWWWWWWWWWWOO.....",
    "OOOOOOOOOOSDDDDGGWWWWWWWWWWOOO.......",
    ".........OSDDGGGWWWWWWWOOOO..........",
    ".......OSDDDOOOOOOOOOOO..............",
    ".....OSDDOO..........................",
    "...OSDOOO............................",
    ".OOO.................................",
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
