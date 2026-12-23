//! Every cell shape straddling the pipe-chunk / scanner refill boundary at
//! every offset reads the same as the generic path.
mod common;
use common::*;
use vg_core::WorkbookSource;

fn build(pad: usize, defeat: bool) -> String {
    let mut d = String::new();
    let mut r = 1;
    // Fill to just before the 256 KiB boundary (the XML prefix is ~200 bytes).
    while d.len() < 262_144 - 400 {
        d.push_str(&format!(
            "<row r=\"{r}\"><c r=\"A{r}\"><v>{r}</v></c></row>"
        ));
        r += 1;
    }
    d.push_str(&" ".repeat(pad));
    let shapes = [
        "<c r=\"A{R}\" s=\"1\" t=\"s\"><v>1</v></c>",
        "<c r=\"B{R}\" t=\"str\"><v>hello &amp; world</v></c>",
        "<c r=\"C{R}\"/>",
        "<c r=\"D{R}\" s=\"2\"/>",
        "<c r=\"E{R}\" t=\"b\"><v>1</v></c>",
        "<c r=\"F{R}\"><f>1+1</f><v>2</v></c>",
        "<c r=\"G{R}\" t=\"inlineStr\"><is><t>x</t></is></c>",
        "<c r=\"H{R}\"><v>123456.75</v></c>",
    ];
    for k in 0..6 {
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
        let _ = k;
    }
    sheet_xml(&d, "")
}

#[test]
fn boundary_every_offset() {
    for pad in 0..420 {
        let a = open_all(
            Book::new()
                .sst(&["<si><t>z</t></si>", "<si><t>o</t></si>"])
                .sheet("S", build(pad, false))
                .build(),
        );
        let b = open_all(
            Book::new()
                .sst(&["<si><t>z</t></si>", "<si><t>o</t></si>"])
                .sheet("S", build(pad, true))
                .build(),
        );
        let (ga, gb) = (grid(&*a.sheet(0)), grid(&*b.sheet(0)));
        assert_eq!(ga, gb, "pad {pad}");
        let last = ga.last().unwrap();
        assert_eq!(last[0], text("o"), "pad {pad}");
        assert_eq!(last[7], n(123456.75), "pad {pad}");
    }
}
