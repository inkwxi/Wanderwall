"""生成「随遇 Wanderwall」图标（纯标准库，无第三方依赖）。

输出：
  assets/icon.png  256x256 窗口图标
  assets/icon.ico  多尺寸图标（16/32/48/64/256），供 exe 资源与托盘使用

设计：深蓝到青绿的渐变天空、暖色太阳、双层山影与少量星点，
      对应「随遇」——在路上、随遇而安的壁纸应用。
"""

import math
import os
import struct
import zlib

OUT_DIR = os.path.dirname(os.path.abspath(__file__))


def lerp(a, b, t):
    return a + (b - a) * t


def rounded_rect(x, y, w, h, r):
    cx = min(max(x, r), w - r)
    cy = min(max(y, r), h - r)
    dx, dy = x - cx, y - cy
    return dx * dx + dy * dy <= r * r


def point_in_poly(x, y, pts):
    inside = False
    j = len(pts) - 1
    for i in range(len(pts)):
        xi, yi = pts[i]
        xj, yj = pts[j]
        if (yi > y) != (yj > y) and x < (xj - xi) * (y - yi) / (yj - yi) + xi:
            inside = not inside
        j = i
    return inside


def render(size, ss=4):
    """在 size*ss 分辨率上绘制并降采样，返回 RGBA 字节。"""
    n = size * ss
    radius = n * 0.225
    sky_top = (16, 30, 56)
    sky_bottom = (40, 98, 112)
    sun = (255, 226, 164)
    back_mountain = (34, 78, 96)
    front_mountain = (13, 38, 54)

    def poly(scaled):
        return [(p[0] * n, p[1] * n) for p in scaled]

    back = poly([(0, .78), (.24, .52), (.44, .70), (.70, .44), (1, .74), (1, 1), (0, 1)])
    front = poly([(0, .90), (.20, .69), (.46, .88), (.74, .65), (1, .87), (1, 1), (0, 1)])
    sun_x, sun_y, sun_r = n * .70, n * .30, n * .105
    glow_r = n * .20
    stars = [(n * .18, n * .22), (n * .29, n * .14), (n * .13, n * .34)]

    rows = []
    for py in range(size):
        row = bytearray()
        for px in range(size):
            acc = [0.0, 0.0, 0.0, 0.0]
            for sy in range(ss):
                for sx in range(ss):
                    x = px * ss + sx + .5
                    y = py * ss + sy + .5
                    if not rounded_rect(x, y, n, n, radius):
                        continue
                    t = y / n
                    r = lerp(sky_top[0], sky_bottom[0], t)
                    g = lerp(sky_top[1], sky_bottom[1], t)
                    b = lerp(sky_top[2], sky_bottom[2], t)
                    a = 255.0

                    dx, dy = x - sun_x, y - sun_y
                    dist = math.hypot(dx, dy)
                    if dist < glow_r:
                        glow = (1.0 - dist / glow_r) ** 2 * .35
                        r = lerp(r, sun[0], glow)
                        g = lerp(g, sun[1], glow)
                        b = lerp(b, sun[2], glow)
                    if dist < sun_r:
                        edge = min(1.0, (sun_r - dist) / (n * .006))
                        r = lerp(r, sun[0], edge)
                        g = lerp(g, sun[1], edge)
                        b = lerp(b, sun[2], edge)

                    if point_in_poly(x, y, back):
                        r, g, b = back_mountain
                    if point_in_poly(x, y, front):
                        r, g, b = front_mountain

                    for (sx0, sy0) in stars:
                        if math.hypot(x - sx0, y - sy0) < n * .010:
                            r, g, b = 226, 238, 255

                    acc[0] += r
                    acc[1] += g
                    acc[2] += b
                    acc[3] += a
            count = ss * ss
            row.extend(bytes(int(round(v / count)) for v in acc))
        rows.append(bytes(row))
    return size, n, rows


def png_chunk(tag, data):
    return (
        struct.pack(">I", len(data))
        + tag
        + data
        + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    )


def encode_png(size, rows):
    raw = b"".join(b"\x00" + row for row in rows)
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", ihdr)
        + png_chunk(b"IDAT", zlib.compress(raw, 9))
        + png_chunk(b"IEND", b"")
    )


def main():
    images = {}
    for size in (16, 32, 48, 64, 256):
        ss = 4 if size >= 64 else 6
        s, _, rows = render(size, ss)
        images[size] = encode_png(s, rows)

    with open(os.path.join(OUT_DIR, "icon.png"), "wb") as f:
        f.write(images[256])

    entries = list(images.items())
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = 6 + 16 * len(entries)
    body = b""
    for size, data in entries:
        b = 0 if size >= 256 else size
        body += struct.pack("<BBBBHHII", b, b, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    with open(os.path.join(OUT_DIR, "icon.ico"), "wb") as f:
        f.write(header + body + b"".join(data for _, data in entries))

    print("generated:", os.path.join(OUT_DIR, "icon.png"), os.path.join(OUT_DIR, "icon.ico"))


if __name__ == "__main__":
    main()
