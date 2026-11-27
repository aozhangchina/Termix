# -*- coding: utf-8 -*-
"""Termix 图标定稿版（深色终端窗口）

输出（assets/）：
  termix-1024.png   预览/母版
  termix.ico        16/24/32/48/64/128/256 多尺寸
  icon-256.rgba     256x256 裸 RGBA（给 Rust include_bytes! 当窗口图标，零依赖解码）
"""
import os
from PIL import Image, ImageDraw

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)))
SS = 4
W = 1024
S = W * SS

# 配色（比候选稿更拉开层次，避免深色糊成一块）
BAR_TOP = (0x2A, 0x33, 0x45)
BAR_BOT = (0x22, 0x2A, 0x39)
BODY_TOP = (0x1B, 0x21, 0x2D)
BODY_BOT = (0x0E, 0x11, 0x18)
CYAN = (0x6F, 0xC3, 0xFF)
DOTS = [(0xF8, 0x6D, 0x62), (0xF2, 0xB6, 0x3C), (0x3F, 0xC7, 0x5C)]

BAR_H = 0.235
RAD = 0.222


def vgrad(size, c1, c2):
    n = 512
    small = Image.new("RGB", (n, n))
    px = small.load()
    for y in range(n):
        t = y / (n - 1)
        px_row = (int(c1[0] + (c2[0] - c1[0]) * t),
                  int(c1[1] + (c2[1] - c1[1]) * t),
                  int(c1[2] + (c2[2] - c1[2]) * t))
        for x in range(n):
            px[x, y] = px_row
    return small.resize((size, size), Image.BICUBIC)


def squircle(size, rad_frac=RAD):
    m = Image.new("L", (size, size), 0)
    ImageDraw.Draw(m).rounded_rectangle(
        [0, 0, size - 1, size - 1], radius=int(size * rad_frac), fill=255)
    return m


def band_mask(size, y0, y1):
    """只在 y0..y1 之间为白（用于裁标题栏）"""
    m = Image.new("L", (size, size), 0)
    ImageDraw.Draw(m).rectangle([0, int(size * y0), size - 1, int(size * y1)], fill=255)
    return m


def stroke(d, pts, width, color):
    w = int(width)
    d.line([(int(x), int(y)) for x, y in pts], fill=color, width=w, joint="curve")
    r = w / 2
    for x, y in (pts[0], pts[-1]):
        d.ellipse([x - r, y - r, x + r, y + r], fill=color)


img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
mask = squircle(S)

# 正文渐变
img.paste(vgrad(S, BODY_TOP, BODY_BOT), (0, 0), mask)

# 标题栏（裁进圆角）
bar = Image.new("RGB", (S, S))
bar.paste(vgrad(S, BAR_TOP, BAR_BOT), (0, 0))
bar = bar.convert("RGBA")
title_mask = Image.composite(band_mask(S, 0.0, BAR_H), Image.new("L", (S, S), 0), mask)
img.paste(bar, (0, 0), title_mask)

d = ImageDraw.Draw(img)

# 标题栏分隔线
d.line([(0, S * BAR_H), (S, S * BAR_H)], fill=(255, 255, 255, 20), width=max(1, int(S * 0.0035)))

# 三个窗口按钮
cy, r = S * 0.118, S * 0.0275
for i, c in enumerate(DOTS):
    x = S * (0.105 + i * 0.082)
    d.ellipse([x - r, cy - r, x + r, cy + r], fill=c + (255,))

# 青色 >_（正文区域居中）
sub = Image.new("RGBA", (S, S), (0, 0, 0, 0))
sd = ImageDraw.Draw(sub)
gw = S * 0.094
ox = -S * 0.012
stroke(sd, [(S * 0.288 + ox, S * 0.392),
            (S * 0.440 + ox, S * 0.603),
            (S * 0.288 + ox, S * 0.814)], gw, CYAN + (255,))
stroke(sd, [(S * 0.503 + ox, S * 0.814),
            (S * 0.722 + ox, S * 0.814)], gw, CYAN + (255,))
img.alpha_composite(sub)

master = img.resize((W, W), Image.LANCZOS)
master.save(os.path.join(OUT, "termix-1024.png"))
master.resize((512, 512), Image.LANCZOS).save(os.path.join(OUT, "termix-512.png"))

def write_ico(path, src, sizes):
    """手写 ICO：<=128 用 32bpp BMP 条目，256 用 PNG（Windows 惯例，兼容性最好）"""
    import struct, io
    blobs = []
    for s in sizes:
        im = src.resize((s, s), Image.LANCZOS)
        if s >= 256:
            buf = io.BytesIO()
            im.save(buf, format="PNG", optimize=True)
            blobs.append(buf.getvalue())
        else:
            px = im.load()
            rows = []
            for y in range(s - 1, -1, -1):          # BMP 自下而上
                row = bytearray()
                for x in range(s):
                    r, g, b, a = px[x, y]
                    row += bytes((b, g, r, a))       # BGRA
                rows.append(bytes(row))
            xor = b"".join(rows)
            mask_row = ((s + 31) // 32) * 4
            and_mask = b"\x00" * (mask_row * s)     # 全 0：靠 alpha 通道决定透明
            hdr = struct.pack("<IiiHHIIiiII", 40, s, s * 2, 1, 32, 0,
                              len(xor) + len(and_mask), 0, 0, 0, 0)
            blobs.append(hdr + xor + and_mask)

    n = len(sizes)
    out = bytearray(struct.pack("<HHH", 0, 1, n))
    offset = 6 + 16 * n
    for s, blob in zip(sizes, blobs):
        out += struct.pack("<BBBBHHII", 0 if s >= 256 else s, 0 if s >= 256 else s,
                           0, 0, 1, 32, len(blob), offset)
        offset += len(blob)
    for blob in blobs:
        out += blob
    open(path, "wb").write(out)


sizes = [16, 24, 32, 48, 64, 128, 256]
write_ico(os.path.join(OUT, "termix.ico"), master, sizes)

m256 = master.resize((256, 256), Image.LANCZOS)
with open(os.path.join(OUT, "icon-256.rgba"), "wb") as f:
    f.write(m256.tobytes())

print("ico entries:", sizes)
print("rgba bytes:", os.path.getsize(os.path.join(OUT, "icon-256.rgba")))
