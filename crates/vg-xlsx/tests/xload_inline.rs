//! The boundary shapes through the inline (< 256 KiB) path, and stored entries.
mod common;
use common::*;
use vg_core::WorkbookSource;

fn build(fill: usize, pad: usize, defeat: bool) -> String {
    let mut d = String::new();
    let mut r = 1;
    while d.len() < fill {
        d.push_str(&format!(
            "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c></row>"
        ));
        r += 1;
    }
    d.push_str(&" ".repeat(pad));
    let shapes = [
        "<c r=\"A{R}\" s=\"1\" t=\"s\"><v>1</v></c>",
        "<c r=\"B{R}\" t=\"str\"><v>hello &amp; world &#x41;</v></c>",
        "<c r=\"C{R}\"/>",
        "<c r=\"D{R}\" s=\"2\"/>",
        "<c r=\"E{R}\" t=\"b\"><v>1</v></c>",
        "<c r=\"F{R}\"><f>1+1</f><v>2</v></c>",
        "<c r=\"G{R}\" t=\"inlineStr\"><is><t>\u{FEFF}x</t></is></c>",
        "<c r=\"H{R}\"><v>123456.75</v></c>",
        "<c r=\"I{R}\" t=\"str\"><v><![CDATA[a<b]]></v></c>",
    ];
    for _ in 0..6 {
        d.push_str(&format!("<row r=\"{r}\">"));
        for s in shapes {
            let m = s.replace("{R}", &r.to_string());
            d.push_str(&if defeat {
                m.replacen("<c ", "<c  ", 1)
            } else {
                m
            });
        }
        d.push_str("</row>");
        r += 1;
    }
    sheet_xml(&d, "")
}

#[test]
fn inline_boundary_every_offset() {
    for fill in [0usize, 4000, 60_000, 200_000] {
        for pad in 0..300 {
            let mk = |defeat| {
                open_all(
                    Book::new()
                        .sst(&["<si><t>z</t></si>", "<si><t>o</t></si>"])
                        .sheet("S", build(fill, pad, defeat))
                        .build(),
                )
            };
            let (a, b) = (mk(false), mk(true));
            let (ga, gb) = (grid(&*a.sheet(0)), grid(&*b.sheet(0)));
            assert_eq!(ga, gb, "fill {fill} pad {pad}");
            let last = ga.last().unwrap();
            assert_eq!(last[0], text("o"));
            assert_eq!(last[1], text("hello & world A"));
            assert_eq!(last[6], text("\u{FEFF}x"));
            assert_eq!(last[7], n(123456.75));
            assert_eq!(last[8], text("a<b"));
        }
    }
}
