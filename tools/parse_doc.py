#!/usr/bin/env python3
"""parse_doc: 提取文档正文文本（PDF / DOCX / XLSX / PPTX / txt·md·csv·json）。
args: {"path": "/abs/file.docx", "max_chars": 8000(可选), "pages": "1-5"(可选,仅PDF)}
支持：
  .pdf  → pymupdf(优先) / pdftotext 兜底，按页分节
  .docx → zipfile 解 word/document.xml 取段落（无需 python-docx）
  .xlsx → openpyxl，每 sheet 输出 CSV 行（限 200 行/sheet）
  .pptx → zipfile 解 ppt/slides/*.xml 取文本
  .txt/.md/.csv/.tsv/.json → 直接读
"""
import json
import os
import sys
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass


def pdf_text(path, pages_spec):
    try:
        import fitz  # pymupdf
        doc = fitz.open(path)
        n = doc.page_count
        rng = range(n)
        if pages_spec:
            try:
                a, b = pages_spec.split("-")
                rng = range(max(0, int(a) - 1), min(n, int(b)))
            except Exception:
                pass
        out = []
        for i in rng:
            out.append(f"--- 第{i + 1}页 ---\n" + doc.load_page(i).get_text())
        doc.close()
        return "\n".join(out)
    except ImportError:
        pass
    # pdftotext 兜底（缺依赖时给明确安装提示，别吐裸 FileNotFoundError）
    import shutil
    import subprocess
    exe = shutil.which("pdftotext")
    if not exe:
        raise RuntimeError(
            "解析 PDF 需要 pymupdf 或 pdftotext，两者都没有："
            "pip install pymupdf（首选），或安装 poppler 提供 pdftotext"
            "（macOS: brew install poppler；Debian/Ubuntu: apt install poppler-utils）"
        )
    r = subprocess.run([exe, "-layout", path, "-"], capture_output=True, text=True, timeout=60)
    if r.returncode != 0:
        raise RuntimeError(f"pdftotext 失败: {r.stderr[:200]}")
    return r.stdout


def docx_text(path):
    import re
    import zipfile
    with zipfile.ZipFile(path) as z:
        xml = z.read("word/document.xml").decode("utf-8", errors="replace")
    # 段落 <w:p> 内所有 <w:t> 拼接
    paras = []
    for p in re.findall(r"<w:p[ >].*?</w:p>", xml, flags=re.S):
        texts = re.findall(r"<w:t[^>]*>(.*?)</w:t>", p, flags=re.S)
        if texts:
            line = "".join(texts)
            line = (line.replace("&amp;", "&").replace("&lt;", "<")
                    .replace("&gt;", ">").replace("&quot;", '"').replace("&#39;", "'"))
            paras.append(line)
    return "\n".join(paras)


def xlsx_text(path):
    import openpyxl
    wb = openpyxl.load_workbook(path, read_only=True, data_only=True)
    out = []
    for ws in wb.worksheets:
        out.append(f"=== sheet: {ws.title} ===")
        for i, row in enumerate(ws.iter_rows(values_only=True)):
            if i >= 200:
                out.append(f"…（{ws.title} 超过 200 行已截断）")
                break
            cells = ["" if c is None else str(c) for c in row]
            if any(cells):
                out.append("\t".join(cells[:30]))
    wb.close()
    return "\n".join(out)


def pptx_text(path):
    import re
    import zipfile
    out = []
    with zipfile.ZipFile(path) as z:
        slides = sorted([n for n in z.namelist() if re.match(r"ppt/slides/slide\d+\.xml$", n)],
                        key=lambda s: int(re.findall(r"(\d+)", s)[-1]))
        for n in slides:
            xml = z.read(n).decode("utf-8", errors="replace")
            texts = re.findall(r"<a:t>(.*?)</a:t>", xml, flags=re.S)
            num = re.findall(r"(\d+)", n)[-1]
            out.append(f"--- 第{num}页 ---\n" + "".join(texts))
    return "\n".join(out)


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    path = (args.get("path") or "").strip()
    max_chars = int(args.get("max_chars") or 8000)
    pages_spec = (args.get("pages") or "").strip()
    if not path or not os.path.isfile(path):
        return {"type": "result", "ok": False, "text": f"文件不存在: {path}"}
    ext = os.path.splitext(path)[1].lower()
    try:
        if ext == ".pdf":
            text = pdf_text(path, pages_spec)
        elif ext == ".docx":
            text = docx_text(path)
        elif ext == ".xlsx":
            text = xlsx_text(path)
        elif ext == ".pptx":
            text = pptx_text(path)
        elif ext in (".txt", ".md", ".csv", ".tsv", ".json", ".log", ".yaml", ".yml"):
            text = open(path, encoding="utf-8", errors="replace").read()
        elif ext == ".doc":
            return {"type": "result", "ok": False,
                    "text": "旧版 .doc 不支持，请先另存为 .docx（或 terminal 里装 antiword 试）"}
        else:
            return {"type": "result", "ok": False,
                    "text": f"不支持的类型 {ext}（支持 pdf/docx/xlsx/pptx/txt/md/csv/json）"}
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"解析失败: {type(e).__name__}: {e}"}
    text = text.strip()
    if not text:
        return {"type": "result", "ok": True, "text": "（文档没有可提取的文字——可能是扫描件图片，需 OCR）"}
    total = len(text)
    if total > max_chars:
        text = text[:max_chars] + f"\n…[全文共 {total} 字符，已截断到 {max_chars}]"
    return {"type": "result", "ok": True, "text": text}


print(json.dumps(main(), ensure_ascii=False))
