#!/usr/bin/env python3
"""Render REPORT.md to a nicely formatted PDF (CJK-aware) using fpdf2."""
import re
import sys

from fpdf import FPDF
from markdown_it import MarkdownIt

FONT_DIR = "/usr/share/fonts/opentype/noto"
REGULAR = f"{FONT_DIR}/NotoSansCJK-Regular.ttc"
BOLD = f"{FONT_DIR}/NotoSansCJK-Bold.ttc"
MONO = "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf"


class Report(FPDF):
    def __init__(self):
        super().__init__(orientation="P", unit="mm", format="A4")
        self.add_font("noto", "", REGULAR)
        self.add_font("noto", "B", BOLD)
        self.add_font("mono", "", MONO)
        self.set_auto_page_break(True, margin=18)
        self.add_page()
        self.set_margins(18, 16, 18)
        self.set_font("noto", "", 10)

    def header(self):
        if self.page_no() == 1:
            return
        self.set_font("noto", "", 8)
        self.set_text_color(120, 120, 120)
        self.cell(0, 6, "ext4-extract-rs 开发测试报告", align="R")
        self.ln(8)
        self.set_text_color(0, 0, 0)

    def footer(self):
        self.set_y(-14)
        self.set_font("noto", "", 8)
        self.set_text_color(120, 120, 120)
        self.cell(0, 8, f"第 {self.page_no()} 页", align="C")
        self.set_text_color(0, 0, 0)

    # ---- inline markdown -------------------------------------------------
    def rich(self, text, size=10, style=""):
        """Render inline text with **bold** and `code` runs."""
        parts = re.split(r"(\*\*.+?\*\*|`[^`]+`)", text)
        for p in parts:
            if not p:
                continue
            if p.startswith("**") and p.endswith("**"):
                self.set_font("noto", "B", size)
                self.write(5.2, p[2:-2])
            elif p.startswith("`") and p.endswith("`"):
                self.set_font("mono", "", size - 1)
                self.set_text_color(20, 90, 140)
                self.write(5.2, p[1:-1])
                self.set_text_color(0, 0, 0)
            else:
                self.set_font("noto", style, size)
                self.write(5.2, p)
        self.ln(5.2)


def plain(text):
    text = re.sub(r"\*\*|`", "", text)
    return text.replace("✅", "√").replace("❌", "×").replace("⚠", "!")


def has_cjk(s):
    return any(ord(c) > 0x2E80 for c in s)


def render(md_path, pdf_path):
    md = open(md_path, encoding="utf-8").read()
    parser = MarkdownIt("commonmark").enable("table")
    tokens = parser.parse(md)

    pdf = Report()
    i = 0
    n = len(tokens)
    while i < n:
        t = tokens[i]
        typ = t.type

        if typ == "heading_open":
            level = int(t.tag[1])
            text = tokens[i + 1].content
            size = {1: 17, 2: 13.5, 3: 11.5}.get(level, 11)
            pdf.ln(3 if level > 1 else 1)
            pdf.set_font("noto", "B", size)
            pdf.set_text_color(20, 40, 80) if level <= 2 else pdf.set_text_color(40, 40, 40)
            pdf.multi_cell(0, size * 0.62, plain(text))
            pdf.set_text_color(0, 0, 0)
            if level == 1:
                pdf.set_draw_color(20, 40, 80)
                pdf.set_line_width(0.5)
                y = pdf.get_y() + 1
                pdf.line(18, y, 192, y)
                pdf.ln(3)
            else:
                pdf.ln(1.5)
            i += 3
            continue

        if typ == "paragraph_open":
            inline = tokens[i + 1]
            pdf.rich(inline.content)
            pdf.ln(1.5)
            i += 3
            continue

        if typ == "bullet_list_open":
            pdf.ln(0.5)
            i += 1
            while i < n and tokens[i].type != "bullet_list_close":
                if tokens[i].type == "list_item_open":
                    # collect inline content of this item
                    j = i + 1
                    content = ""
                    while j < n and tokens[j].type != "list_item_close":
                        if tokens[j].type == "inline":
                            content += tokens[j].content
                        j += 1
                    pdf.set_font("noto", "", 10)
                    pdf.set_x(22)
                    pdf.write(5.2, "•  ")
                    pdf.set_x(26)
                    pdf.rich(content)
                    i = j
                i += 1
            pdf.ln(1.5)
            i += 1
            continue

        if typ == "fence" or typ == "code_block":
            code = t.content.rstrip("\n")
            pdf.set_fill_color(244, 246, 248)
            for line in code.split("\n"):
                if pdf.get_y() > 270:
                    pdf.add_page()
                # CJK lines need the CJK font; ASCII lines stay monospaced
                if has_cjk(line):
                    pdf.set_font("noto", "", 8.6)
                else:
                    pdf.set_font("mono", "", 8.2)
                pdf.set_x(20)
                pdf.cell(172, 4.4, line, fill=True, new_x="LMARGIN", new_y="NEXT")
            pdf.ln(2.5)
            i += 1
            continue

        if typ == "table_open":
            rows = []
            i += 1
            cur = []
            while i < n and tokens[i].type != "table_close":
                if tokens[i].type == "tr_open":
                    cur = []
                elif tokens[i].type == "inline":
                    cur.append(plain(tokens[i].content))
                elif tokens[i].type == "tr_close":
                    rows.append(cur)
                i += 1
            if rows:
                ncols = max(len(r) for r in rows)
                # column widths proportional to content length
                maxlen = [1] * ncols
                for r in rows:
                    for c, v in enumerate(r):
                        if c < ncols:
                            maxlen[c] = max(maxlen[c], min(len(v), 60))
                total = sum(maxlen)
                avail = 174.0
                widths = [max(avail * m / total, 14) for m in maxlen]
                scale = avail / sum(widths)
                widths = [w * scale for w in widths]

                pdf.set_font("noto", "", 8.5)
                for ri, r in enumerate(rows):
                    header = ri == 0
                    # compute row height
                    heights = []
                    for c in range(ncols):
                        txt = r[c] if c < len(r) else ""
                        lines = pdf.multi_cell(
                            widths[c], 4.6, txt, dry_run=True, output="LINES"
                        )
                        heights.append(max(1, len(lines)))
                    rh = max(heights) * 4.6 + 1.6
                    if pdf.get_y() + rh > 272:
                        pdf.add_page()
                    x0, y0 = pdf.get_x(), pdf.get_y()
                    x = x0
                    for c in range(ncols):
                        txt = r[c] if c < len(r) else ""
                        if header:
                            pdf.set_fill_color(230, 236, 245)
                            pdf.set_font("noto", "B", 8.5)
                        else:
                            pdf.set_fill_color(255, 255, 255)
                            pdf.set_font("noto", "", 8.5)
                        pdf.rect(x, y0, widths[c], rh, style="DF")
                        pdf.set_xy(x, y0 + 0.8)
                        pdf.multi_cell(widths[c], 4.6, txt, align="L")
                        x += widths[c]
                    pdf.set_xy(x0, y0 + rh)
                pdf.ln(3)
            i += 1
            continue

        if typ == "hr":
            pdf.set_draw_color(180, 180, 180)
            y = pdf.get_y() + 1
            pdf.line(18, y, 192, y)
            pdf.ln(4)
            i += 1
            continue

        i += 1

    pdf.output(pdf_path)
    print("PDF written:", pdf_path)


if __name__ == "__main__":
    render(sys.argv[1], sys.argv[2])
