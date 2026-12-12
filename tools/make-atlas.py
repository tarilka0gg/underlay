#!/usr/bin/env python3
"""Render the glyph atlases in assets/ from JetBrains Mono Bold (SIL OFL 1.1).

Each atlas is one row of 48x96 grayscale cells, glyphs sorted by ink:
  mini.png     " .:ilcxoa08@"                (half-size letters, 2x2 per cell)
  letters.png  " .:-=icoxzaeuvnsXZ0OQ8%#@"   (one big letter per cell)
Needs pycairo and PangoCairo (PyGObject). Run from the repository root.
"""
import cairo, gi
gi.require_version("Pango", "1.0")
gi.require_version("PangoCairo", "1.0")
from gi.repository import Pango, PangoCairo

W, H = 48, 96

def atlas(chars, path):
    surface = cairo.ImageSurface(cairo.FORMAT_A8, W * len(chars), H)
    cr = cairo.Context(surface)
    desc = Pango.FontDescription("JetBrains Mono Bold")
    desc.set_absolute_size(H * 0.78 * Pango.SCALE)
    for i, ch in enumerate(chars):
        layout = PangoCairo.create_layout(cr)
        layout.set_font_description(desc)
        layout.set_text(ch, -1)
        ink, logical = layout.get_pixel_extents()
        cr.move_to(i * W + (W - logical.width) / 2, (H - logical.height) / 2)
        PangoCairo.show_layout(cr, layout)
    # A8 -> 8-bit grayscale PNG via an RGB24 copy
    out = cairo.ImageSurface(cairo.FORMAT_RGB24, surface.get_width(), H)
    c2 = cairo.Context(out)
    c2.set_source_rgb(1, 1, 1)
    c2.mask_surface(surface, 0, 0)
    out.write_to_png(path)

atlas(" .:ilcxoa08@", "assets/mini.png")
atlas(" .:-=icoxzaeuvnsXZ0OQ8%#@", "assets/letters.png")
