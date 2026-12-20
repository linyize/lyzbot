"""TOML 读取兼容层：
- Python 3.11+：用标准库 tomllib；
- 更老的 Python（如 3.9）：用内置迷你解析器（够读 ~/.lyzbot/config.toml：
  [section] / [[array-of-tables]] / key = "str"|123|true|[...] ，支持点路径表头）。
调用方式与 tomllib 一致：load(file_obj) / loads(str_or_bytes)。
"""
try:
    import tomllib as _std  # Python 3.11+
except ImportError:  # 3.9/3.10
    _std = None


def _strip_comment(line):
    out = []
    quote = None
    esc = False
    for ch in line:
        if esc:
            out.append(ch)
            esc = False
            continue
        if quote:
            out.append(ch)
            if ch == "\\" and quote == '"':
                esc = True
            elif ch == quote:
                quote = None
            continue
        if ch in ('"', "'"):
            quote = ch
            out.append(ch)
            continue
        if ch == "#":
            break
        out.append(ch)
    return "".join(out).strip()


def _parse_value(v):
    v = v.strip()
    if not v:
        return ""
    if v[0] in ('"', "'") and v[-1] == v[0] and len(v) >= 2:
        s = v[1:-1]
        if v[0] == '"':
            s = s.replace('\\"', '"').replace("\\n", "\n").replace("\\t", "\t").replace("\\\\", "\\")
        return s
    if v in ("true", "false"):
        return v == "true"
    if v.startswith("[") and v.endswith("]"):
        inner = v[1:-1].strip()
        if not inner:
            return []
        items, buf, quote = [], "", None
        for ch in inner:
            if quote:
                buf += ch
                if ch == quote:
                    quote = None
            elif ch in ('"', "'"):
                quote = ch
                buf += ch
            elif ch == ",":
                items.append(_parse_value(buf))
                buf = ""
            else:
                buf += ch
        if buf.strip():
            items.append(_parse_value(buf))
        return items
    try:
        if any(c in v for c in ".eE") and not v.lower().startswith("0x"):
            return float(v)
        return int(v)
    except ValueError:
        return v


def _mini_loads(text):
    root = {}
    cur = root
    for raw in text.splitlines():
        line = _strip_comment(raw)
        if not line:
            continue
        if line.startswith("[[") and line.endswith("]]"):
            path = [p.strip() for p in line[2:-2].split(".")]
            node = root
            for p in path[:-1]:
                node = node.setdefault(p, {})
            arr = node.setdefault(path[-1], [])
            cur = {}
            arr.append(cur)
            continue
        if line.startswith("[") and line.endswith("]"):
            path = [p.strip() for p in line[1:-1].split(".")]
            cur = root
            for p in path:
                cur = cur.setdefault(p, {})
            continue
        if "=" in line:
            k, v = line.split("=", 1)
            cur[k.strip()] = _parse_value(v)
    return root


def loads(s):
    if isinstance(s, bytes):
        s = s.decode("utf-8", "replace")
    if _std is not None:
        return _std.loads(s)
    return _mini_loads(s)


def load(f):
    return loads(f.read())
