// A4, no margin: the page is the ruler. Everything is in millimetres, so a
// real ruler held against the screen measures the page's own geometry.
#set page(width: 210mm, height: 297mm, margin: 0mm, fill: white)
#set text(font: "New Computer Modern", size: 9pt, fill: black)

#let bar(x, y, len, t: 0.25mm) = place(top + left, dx: x * 1mm, dy: y * 1mm, rect(width: len * 1mm, height: t, fill: black))
#let vbar(x, y, len, t: 0.25mm) = place(top + left, dx: x * 1mm, dy: y * 1mm, rect(width: t, height: len * 1mm, fill: black))
#let label(x, y, w, body, size: 7pt) = place(top + left, dx: (x - w / 2) * 1mm, dy: y * 1mm, box(width: w * 1mm, align(center, text(size: size, body))))
#let lbl(x, y, body, size: 7pt) = place(top + left, dx: x * 1mm, dy: y * 1mm, text(size: size, body))

#lbl(15, 12, [*Actual size test — A4, 210 × 297 mm*], size: 12pt)
#lbl(15, 20, [Hold a real ruler against the 160 mm scale below. If it reads 160 mm, the viewer is
drawing this page at its real size, and “100%” is true.])
#lbl(15, 34, [160 mm scale, ticks every millimetre:], size: 8pt)

// The long scale: 160 mm, mm ticks, cm labels.
#let y0 = 60
#let x0 = 20
#bar(x0, y0, 160, t: 0.3mm)
#for mm in range(0, 161) {
  let len = if calc.rem(mm, 10) == 0 { 6 } else if calc.rem(mm, 5) == 0 { 4 } else { 2 }
  vbar(x0 + mm, y0 - len, len, t: 0.2mm)
  if calc.rem(mm, 10) == 0 {
    label(x0 + mm, y0 - 11, 10, [#(mm / 10)])
  }
}

// Two short bars a ruler can be laid on without counting ticks.
#lbl(x0, 78, [100 mm], size: 8pt)
#bar(x0, 86, 100, t: 0.5mm)
#lbl(x0, 92, [50 mm], size: 8pt)
#bar(x0, 100, 50, t: 0.5mm)

// A card of the same size the viewer's dialog draws: ISO/IEC 7810 ID-1.
#bar(120, 84, 85.6, t: 0.3mm)
#vbar(120, 84, 53.98, t: 0.3mm)
#vbar(205.6, 84, 53.98, t: 0.3mm)
#bar(120, 137.68, 85.6, t: 0.3mm)
#lbl(120, 141, [bank card · 85.60 × 53.98 mm], size: 7pt)

// A 50 mm square, and the page's own edge as the outer reference.
#bar(40, 160, 50, t: 0.3mm)
#vbar(40, 160, 50, t: 0.3mm)
#vbar(90, 160, 50, t: 0.3mm)
#bar(40, 210, 50, t: 0.3mm)
#lbl(40, 213, [50 mm square], size: 7pt)

// Vertical scale, for checking that y is not scaled differently from x.
#vbar(195, 160, 100, t: 0.4mm)
#for mm in range(0, 101) {
  let len = if calc.rem(mm, 10) == 0 { 5 } else if calc.rem(mm, 5) == 0 { 3 } else { 1.5 }
  bar(195 - len, 160 + mm, len, t: 0.2mm)
}
#lbl(150, 158, [100 mm vertical], size: 7pt)

#lbl(15, 245, [A4 at 100% is 210 × 297 mm. On a 4K 14″ panel (324 ppi) it is 2678 × 3788 device pixels,
or 1339 × 1894 CSS pixels at a device pixel ratio of 2.], size: 8pt)
#lbl(15, 258, [This page is a plain A4 PDF: any viewer can open it, and any ruler can check it.], size: 8pt)
