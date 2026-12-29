// Mermaid 安全与渲染回归测试：覆盖 BUG-299 CSS 清洗变异绕过、BUG-514 离屏沙箱坍缩、BUG-029 暗色 subgraph 对比度穿透。

import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  cleanCssDeclarations,
  MermaidBlock,
  sanitizeSvgStyle,
} from "../src/components/MermaidBlock";
import { fixMermaidDarkContrast } from "../src/components/mermaidContrast";
import { MAX_SVG_SANITIZE_NODES, sanitizeSvgTree } from "../src/components/mermaidSanitize";

const SVG_NS = "http://www.w3.org/2000/svg";

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn<(id: string, text: string, container?: Element) => Promise<{ svg: string }>>(
    async () => ({ svg: `<svg xmlns="${SVG_NS}"><text>ok</text></svg>` }),
  ),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));

afterEach(() => {
  cleanup();
  mermaidMock.initialize.mockReset();
  mermaidMock.render.mockReset();
  mermaidMock.render.mockImplementation(async () => ({
    svg: `<svg xmlns="${SVG_NS}"><text>ok</text></svg>`,
  }));
  vi.restoreAllMocks();
});

describe("BUG-299: SVG CSS 清洗器防单趟删除拼合变异绕过与外部向量拦截", () => {
  const DANGEROUS_PAYLOADS = [
    "background: urjavascript:l(https://evil.test/a.png)",
    "background: urexpression()l(https://evil.test/b.png)",
    "background: urbehavior:x;l(https://evil.test/c.png)",
    'background: imajavascript:ge-set("https://evil.test/d.png" 1x)',
    'background: -webkit-imajavascript:ge-set("https://evil.test/e.png" 1x)',
    "width: exjavascript:pression(alert(1))",
    "behajavascript:vior: url(https://evil.test/f.htc)",
    "-moz-bindjavascript:ing: url(https://evil.test/g.xml)",
    "background: jexpression()avascript:alert(1)",
    "background: vbjavascript:script:msgbox(1)",
    "background: dajavascript:ta:image/svg+xml,<svg/>",
    'background: @imjavascript:port "https://evil.test/h.css"',
    "background: u/*x*/rl(https://evil.test/i.png)",
    "background: url(/*x*/https://evil.test/j.png)",
    "background: /*/*/url(https://evil.test/k.png)",
    "background: image-/*x*/set('https://evil.test/l.png' 1x)",
    "background: expr/*x*/ession(alert(1))",
    "background: java/*x*/script:alert(1)",
    'background: \\75 rl("https://evil.test/m.png")',
    "background: \\6a avascript:alert(1)",
    'background: url("#ok") url("https://evil.test/n.png")',
    'background: url("#ok" "https://evil.test/o.png")',
    "background: url(data:image/svg+xml,#x)",
    "background: url(//evil.test/#x)",
    'background: image("https://evil.test/p.png")',
    'background: src("https://evil.test/q.png")',
    "behavior: url(#local)",
    "-moz-binding: url(#local)",
  ];

  const FORBIDDEN_OUTPUT_RE =
    /evil\.test|javascript\s*:|vbscript\s*:|data\s*:|expression\s*\(|image-set\s*\(|behavior\s*:|-moz-binding\s*:|@import/i;

  it("cleanCssDeclarations 对所有变异/混淆/外部载荷整条丢弃且满足不动点幂等性", () => {
    for (const payload of DANGEROUS_PAYLOADS) {
      const mixed = `fill: #18181b; ${payload}; marker-end: url("#arrow")`;
      const cleaned = cleanCssDeclarations(mixed);
      expect(cleaned, payload).not.toMatch(FORBIDDEN_OUTPUT_RE);
      expect(cleaned, payload).toContain("fill:#18181b");
      expect(cleaned, payload).toContain('marker-end:url("#arrow")');
      expect(cleanCssDeclarations(cleaned), payload).toBe(cleaned);
    }
    // 未闭合 url( 触发 fail-closed，阻断尾部残留并保留其前安全声明
    expect(cleanCssDeclarations("fill: #18181b; background: url(#unclosed; color: red")).toBe(
      "fill:#18181b",
    );
  });

  it("sanitizeSvgStyle 拦截 <style> 内变异载荷、注释伪装 @import 与带外部 url 的 @media", () => {
    const rawCss = [
      `@im/*x*/port "https://evil.test/1.css";`,
      `@imjavascript:port url("https://evil.test/2.css");`,
      `@media (background: url(https://evil.test/m.png)) { .bad-media { fill: red; } }`,
      `.mut { fill: #22c55e; ${DANGEROUS_PAYLOADS.join("; ")}; marker-start: url('#dot'); }`,
      `@media screen { .safe { stroke: rgba(24, 24, 27, 0.8); mask: url( #m ); } }`,
    ].join("\n");

    const sanitized = sanitizeSvgStyle(rawCss, "mmd-299");
    expect(sanitized).not.toMatch(FORBIDDEN_OUTPUT_RE);
    expect(sanitized).not.toContain(".bad-media");
    expect(sanitized).toContain("#mmd-299 .mut{fill:#22c55e;marker-start:url('#dot')}");
    expect(sanitized).toContain("#mmd-299 .safe{stroke:rgba(24, 24, 27, 0.8);mask:url( #m )}");
    expect(sanitizeSvgStyle(sanitized, "mmd-299")).toBe(sanitized);
  });

  it("MermaidBlock 端到端挂载清洗 <style>、内联 style 与非 style SVG 属性的变异载荷", async () => {
    const css = [
      `.node { fill: #10b981; background: urjavascript:l(https://evil.test/style.png); }`,
      `.only-bad { background: urexpression()l(https://evil.test/drop.png); }`,
    ].join("\n");
    const svgMarkup = [
      `<svg id="mmd-e2e" xmlns="${SVG_NS}">`,
      `<style><![CDATA[${css}]]></style>`,
      `<rect id="mut-inline" style="fill:#38bdf8;background:urjavascript:l(https://evil.test/in.png);width:exjavascript:pression(alert(1))" />`,
      `<rect id="pure-bad" style="background:imajavascript:ge-set('https://evil.test/is.png' 1x)" />`,
      `<path id="attr-check" marker-end='url("#arrow")' fill='url("#ok") url(https://evil.test/attr.png)' filter="url(/*x*/https://evil.test/f.svg)" clip-path="urjavascript:l(https://evil.test/c.svg)" />`,
      `<text>清洗完成</text>`,
      `</svg>`,
    ].join("");
    mermaidMock.render.mockResolvedValue({ svg: svgMarkup });

    const { container } = render(<MermaidBlock code="graph TD; A-->B;" />);
    await screen.findByText("清洗完成");

    const styleText = container.querySelector("#mmd-e2e style")?.textContent ?? "";
    expect(styleText).not.toMatch(FORBIDDEN_OUTPUT_RE);
    expect(styleText).toContain("#mmd-e2e .node{fill:#10b981}");
    expect(styleText).not.toContain(".only-bad");

    const mutInlineStyle = container.querySelector("#mut-inline")?.getAttribute("style") ?? "";
    expect(mutInlineStyle).toBe("fill:#38bdf8");
    expect(container.querySelector("#pure-bad")?.getAttribute("style")).toBeNull();

    const pathEl = container.querySelector("#attr-check");
    expect(pathEl?.getAttribute("marker-end")).toBe('url("#arrow")');
    expect(pathEl?.getAttribute("fill")).toBeNull();
    expect(pathEl?.getAttribute("filter")).toBeNull();
    expect(pathEl?.getAttribute("clip-path")).toBeNull();
  });
});

describe("BUG-514: 离屏沙箱移除 hidden 改用可见布局 CSS 类，避免 4 类图表 getBBox() 归零坍缩", () => {
  const FOUR_DIAGRAMS = [
    ["flowchart", "flowchart TD\n  A[Start] --> B[End]"],
    ["stateDiagram", "stateDiagram-v2\n  [*] --> Active\n  Active --> [*]"],
    ["classDiagram", "classDiagram\n  class Hub\n  class Link\n  Hub --> Link"],
    ["gantt", "gantt\n  title Plan\n  section Core\n  Task A :a1, 2026-01-01, 5d"],
  ] as const;

  it.each(FOUR_DIAGRAMS)(
    "%s 渲染期间沙箱挂载在 document.body、无 hidden 且无内联 style，结束后自动回收",
    async (kind, diagramCode) => {
      let observed: {
        el: HTMLElement;
        connected: boolean;
        hiddenProp: boolean;
        hiddenAttr: boolean;
        ariaHidden: string | null;
        className: string;
        inlineStyle: string | null;
      } | null = null;

      mermaidMock.render.mockImplementation(async (_id, _text, container) => {
        const el = container as HTMLElement | undefined;
        if (el) {
          observed = {
            el,
            connected: el.isConnected && el.parentElement === document.body,
            hiddenProp: el.hidden,
            hiddenAttr: el.hasAttribute("hidden"),
            ariaHidden: el.getAttribute("aria-hidden"),
            className: el.className,
            inlineStyle: el.getAttribute("style"),
          };
        }
        return { svg: `<svg xmlns="${SVG_NS}" viewBox="0 0 320 180"><text>${kind}</text></svg>` };
      });

      const { unmount } = render(<MermaidBlock code={diagramCode} />);
      await screen.findByText(kind);

      expect(observed).not.toBeNull();
      expect(observed!.connected).toBe(true);
      expect(observed!.hiddenProp).toBe(false);
      expect(observed!.hiddenAttr).toBe(false);
      expect(observed!.ariaHidden).toBe("true");
      expect(observed!.className.length).toBeGreaterThan(0);
      expect(observed!.inlineStyle).toBeNull();

      await waitFor(() => {
        expect(observed!.el.isConnected).toBe(false);
        expect(document.body.querySelectorAll(':scope > [aria-hidden="true"]')).toHaveLength(0);
      });
      unmount();
    },
  );
});

describe("BUG-029: 暗色对比度修正优先取节点自身背景，不穿透浅底 subgraph 误刷深底子节点", () => {
  function parseSvg(xml: string): Element {
    return new DOMParser().parseFromString(xml, "image/svg+xml").documentElement;
  }

  it("浅底 subgraph 仅把自身标题刷为深色字，不覆盖显式深底、中深底、默认暗色主题节点及包裹形状子节点", () => {
    const svg = parseSvg(
      `<svg xmlns="${SVG_NS}" viewBox="0 0 600 400">
        <g class="cluster">
          <rect style="fill:#fef08a"/>
          <g class="cluster-label"><text id="sg-title"><tspan id="sg-tspan">浅底分组</tspan></text></g>
          <g class="nodes">
            <g class="node">
              <rect style="fill:#1e293b"/>
              <g class="label"><text id="dark-child" fill="#e2e8f0">显式深底节点</text></g>
            </g>
            <g class="node">
              <rect style="fill:#3b82f6"/>
              <g class="label"><text id="mid-child">中深蓝底节点</text></g>
            </g>
            <g class="node">
              <rect class="basic label-container" width="120" height="40"/>
              <g class="label"><text id="theme-default-child">暗色主题默认节点</text></g>
            </g>
            <g class="node">
              <g class="basic label-container"><path fill="#1f2937"/></g>
              <g class="label"><text id="wrapped-shape-child">包裹形状深底节点</text></g>
            </g>
            <g class="node">
              <rect fill="#111112"/>
              <g class="label"><text id="dark-on-dark" fill="#111111">深底黑字待救援</text></g>
            </g>
          </g>
        </g>
      </svg>`,
    );

    fixMermaidDarkContrast(svg);

    expect(svg.querySelector("#sg-title")?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(svg.querySelector("#sg-tspan")?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(svg.querySelector("#dark-child")?.getAttribute("fill")).toBe("#e2e8f0");
    expect(svg.querySelector("#mid-child")?.getAttribute("fill")).toBeNull();
    expect(svg.querySelector("#theme-default-child")?.getAttribute("fill")).toBeNull();
    expect(svg.querySelector("#wrapped-shape-child")?.getAttribute("fill")).toBeNull();
    expect(svg.querySelector("#dark-on-dark")?.getAttribute("fill")).toBe("rgb(236, 236, 238)");
  });

  it("多层嵌套 subgraph、半透明子节点与透明 label 辅助框均按最近有效背景准确判定对比度", () => {
    const svg = parseSvg(
      `<svg xmlns="${SVG_NS}" viewBox="0 0 600 400">
        <g class="cluster">
          <rect fill="#fef08a"/>
          <g class="cluster">
            <rect fill="#0f172a"/>
            <g class="cluster-label"><text id="inner-sg-title" fill="#f8fafc">内层深底分组</text></g>
            <g class="node">
              <rect fill="#bbf7d0"/>
              <g><rect class="background" style="stroke:none"/><text id="grandchild-light">最内层浅底节点</text></g>
            </g>
          </g>
          <g class="node">
            <rect fill="rgba(15, 23, 42, 0.85)"/>
            <text id="alpha-dark" fill="#f4f4f5">半透明深底节点</text>
          </g>
          <g class="node">
            <rect fill="rgba(255, 255, 255, 0.2)"/>
            <text id="alpha-light" fill="#ffffff">半透明浅叠层</text>
          </g>
        </g>
      </svg>`,
    );

    fixMermaidDarkContrast(svg);

    expect(svg.querySelector("#inner-sg-title")?.getAttribute("fill")).toBe("#f8fafc");
    expect(svg.querySelector("#grandchild-light")?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(svg.querySelector("#alpha-dark")?.getAttribute("fill")).toBe("#f4f4f5");
    expect(svg.querySelector("#alpha-light")?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
  });
});

describe("sanitizeSvgTree 节点数上限防护", () => {
  it("超过 MAX_SVG_SANITIZE_NODES 时 fail-closed 清空子节点与危险根属性并返回 false", () => {
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("id", "mmd-bomb");
    svg.setAttribute("onload", "alert(1)");
    svg.setAttribute("style", "position:fixed");
    const frag = document.createDocumentFragment();
    for (let i = 0; i < MAX_SVG_SANITIZE_NODES; i += 1) {
      const rect = document.createElementNS(SVG_NS, "rect");
      if (i === 0) rect.setAttribute("onclick", "alert(1)");
      frag.appendChild(rect);
    }
    svg.appendChild(frag);

    expect(sanitizeSvgTree(svg, "mmd-bomb")).toBe(false);
    expect(svg.children).toHaveLength(0);
    expect(svg.getAttribute("id")).toBe("mmd-bomb");
    expect(svg.getAttribute("onload")).toBeNull();
    expect(svg.getAttribute("style")).toBeNull();
  });

  it("节点数处于上限内时正常清洗并返回 true", () => {
    const svg = document.createElementNS(SVG_NS, "svg");
    const rect = document.createElementNS(SVG_NS, "rect");
    rect.setAttribute("onclick", "alert(1)");
    rect.setAttribute("fill", "#10b981");
    svg.appendChild(rect);

    expect(sanitizeSvgTree(svg, "mmd-ok")).toBe(true);
    expect(svg.children).toHaveLength(1);
    expect(svg.firstElementChild?.getAttribute("onclick")).toBeNull();
    expect(svg.firstElementChild?.getAttribute("fill")).toBe("#10b981");
  });
});
