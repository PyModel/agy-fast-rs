const SVG_NS = "http://www.w3.org/2000/svg";

// SVG helpers
function svgEl(tag, attrs = {}, textContent = null) {
  const el = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) {
    el.setAttribute(k, String(v));
  }
  if (textContent !== null) el.textContent = textContent;
  return el;
}

export function renderPairedBarChart(container, rows, opts) {
  container.replaceChildren();
  const width = opts.width || 760;
  const labelW = opts.labelWidth || 215;
  const rightPad = opts.rightPad || 92;
  const barAreaW = width - labelW - rightPad;
  const rowH = opts.rowHeight || 48;
  const topPad = 12;
  const height = topPad + rows.length * rowH + 14;
  const maxVal = Math.max(
    opts.minMax || 1,
    ...rows.flatMap((r) => [r.a, r.b ?? 0]),
    opts.capLine ? opts.capLine.value : 0
  );

  const svg = svgEl("svg", {
    viewBox: `0 0 ${width} ${height}`,
    role: "img",
    "aria-label": opts.ariaLabel || "Benchmark bar chart",
  });

  // Subtle vertical grid lines
  for (let i = 0; i <= 4; i++) {
    const gx = labelW + (barAreaW * i) / 4;
    svg.appendChild(
      svgEl("line", {
        x1: gx,
        y1: 4,
        x2: gx,
        y2: height - 10,
        stroke: "var(--border)",
        "stroke-width": 1,
      })
    );
  }

  rows.forEach((row, idx) => {
    const y = topPad + idx * rowH;
    svg.appendChild(
      svgEl(
        "text",
        {
          x: 0,
          y: y + 18,
          fill: "var(--ink)",
          "font-size": 12.5,
          "font-weight": 500,
          "font-family": "var(--font-sans)",
        },
        row.label
      )
    );
    if (row.sublabel) {
      svg.appendChild(
        svgEl(
          "text",
          {
            x: 0,
            y: y + 34,
            fill: "var(--muted)",
            "font-size": 11,
            "font-family": "var(--font-mono)",
          },
          row.sublabel
        )
      );
    }

    const wA = Math.max(3, (row.a / maxVal) * barAreaW);
    const barH = row.b !== undefined ? 12 : 18;
    const yA = row.b !== undefined ? y + 6 : y + 10;

    svg.appendChild(
      svgEl("rect", {
        x: labelW,
        y: yA,
        width: wA,
        height: barH,
        rx: 3,
        fill: row.colorA || "var(--accent)",
      })
    );
    svg.appendChild(
      svgEl(
        "text",
        {
          x: labelW + wA + 6,
          y: yA + barH - 2,
          fill: "var(--ink)",
          "font-size": 11.5,
          "font-weight": 600,
          "font-family": "var(--font-mono)",
        },
        row.labelA
      )
    );

    if (row.b !== undefined) {
      const wB = Math.max(3, (row.b / maxVal) * barAreaW);
      const yB = y + 22;
      svg.appendChild(
        svgEl("rect", {
          x: labelW,
          y: yB,
          width: wB,
          height: barH,
          rx: 3,
          fill: row.colorB || "var(--baseline)",
        })
      );
      svg.appendChild(
        svgEl(
          "text",
          {
            x: labelW + wB + 6,
            y: yB + barH - 2,
            fill: "var(--muted)",
            "font-size": 11,
            "font-family": "var(--font-mono)",
          },
          row.labelB
        )
      );
    }
  });

  if (opts.capLine) {
    const cx = labelW + (opts.capLine.value / maxVal) * barAreaW;
    svg.appendChild(
      svgEl("line", {
        x1: cx,
        y1: 2,
        x2: cx,
        y2: height - 8,
        stroke: "var(--warn)",
        "stroke-width": 1.5,
        "stroke-dasharray": "4 3",
      })
    );
    svg.appendChild(
      svgEl(
        "text",
        {
          x: cx - 4,
          y: 12,
          "text-anchor": "end",
          fill: "var(--warn)",
          "font-size": 10.5,
          "font-weight": 600,
          "font-family": "var(--font-mono)",
        },
        opts.capLine.label
      )
    );
  }

  container.appendChild(svg);
}
