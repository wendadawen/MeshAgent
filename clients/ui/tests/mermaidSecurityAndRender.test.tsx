// Mermaid 安全与渲染回归测试：覆盖 BUG-299 CSS 清洗变异绕过、BUG-514 离屏沙箱坍缩、BUG-029 暗色 subgraph 对比度穿透。

import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  cleanCssDeclarations,
  MermaidBlock,
  sanitizeSvgStyle,
} from "../src/components/MermaidBlock";
import {
  fixMermaidContrast,
  fixMermaidDarkContrast,
  parseCssColor,
  svgElementToDataUrl,
} from "../src/components/mermaidContrast";
import {
  isSafeSvgHref,
  MAX_SVG_SANITIZE_NODES,
  sanitizeSvgTree,
} from "../src/components/mermaidSanitize";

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
  delete document.documentElement.dataset.theme;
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

describe("Mermaid 安全清洗、命名空间与渲染队列回归", () => {
  it("阻断 UI 覆盖属性、:has()、-moz-element()、SMIL discard、非 SVG 节点、@keyframes、超深 @media 与 xlink:show", async () => {
    const cleaned = cleanCssDeclarations(
      "fill:#10b981;position:fixed;inset:0;z-index:9999;top:0;left:0;all:unset;background:-moz-element(#x)",
    );
    expect(cleaned).toBe("fill:#10b981");

    const css = sanitizeSvgStyle(
      "svg:has(+ div){display:none}.ok{fill:#22c55e;position:fixed;inset:0}",
      "mmd-safe",
    );
    expect(css).not.toContain(":has");
    expect(css).not.toContain("display:none");
    expect(css).not.toContain("position");
    expect(css).toContain("#mmd-safe .ok{fill:#22c55e}");

    const deepMedia =
      "@media all{@media all{@media all{@media all{@media all{.too-deep{fill:red}}}}}}";
    const complexCss = [
      `@keyframes spin { from { opacity: 0 } to { opacity: 1 } }`,
      `.unclosed-url { background: url(https://evil.example/unclosed }`,
      `svg { display: none; }`,
      deepMedia,
      `@media screen { .ok-rule { fill: blue } }`,
    ].join("\n");
    const svgMarkup = [
      `<svg id="app" xmlns="${SVG_NS}" xmlns:xlink="http://www.w3.org/1999/xlink">`,
      `<style><![CDATA[${complexCss}]]></style>`,
      `<discard begin="1s"/>`,
      `<link xmlns="http://www.w3.org/1999/xhtml" rel="stylesheet" href="https://evil.example/x.css" />`,
      `<img xmlns="http://www.w3.org/1999/xhtml" src="https://evil.example/p.png" />`,
      `<rect id="r1" fill="url(https://evil.example/no-close" style="background:image-/*x*/set('https://evil.example/a.png' 1x)" />`,
      `<rect id="r2" style="color:green;background:url(/* */https://evil.example/b.png)" />`,
      `<a xlink:href="https://docs.example.com" xlink:show="new"><text>安全节点</text></a>`,
      `</svg>`,
    ].join("");
    mermaidMock.render.mockResolvedValue({ svg: svgMarkup });

    const { container } = render(<MermaidBlock code="graph TD; A-->B;" />);
    await screen.findByText("安全节点");

    const svg = container.querySelector('[class*="canvas"] svg');
    expect(svg?.getAttribute("id")).toMatch(/^mmd-/);
    expect(svg?.getAttribute("id")).not.toBe("app");
    expect(container.querySelector("discard")).toBeNull();
    expect(container.querySelector("link")).toBeNull();
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("#r1")?.getAttribute("fill")).toBeNull();
    expect(container.querySelector("#r1")?.getAttribute("style")).toBeNull();
    expect(container.querySelector("#r2")?.getAttribute("style")).not.toContain("evil.example");
    const anchor = container.querySelector("a")!;
    expect(anchor.getAttribute("xlink:show")).toBeNull();
    expect(anchor.getAttributeNS("http://www.w3.org/1999/xlink", "show")).toBeNull();

    const styleText = container.querySelector("style")?.textContent ?? "";
    expect(styleText).not.toContain("#app");
    expect(styleText).not.toContain("@keyframes");
    expect(styleText).not.toContain("evil.example");
    expect(styleText).not.toContain(".too-deep");
    expect(styleText).toContain(".ok-rule");
  });

  it("非 SVG 根节点回落源码展示；isSafeSvgHref 阻断凭证 URL 与 BiDi 控制字符", async () => {
    expect(isSafeSvgHref("https://example.com/docs")).toBe(true);
    expect(isSafeSvgHref("#node-1")).toBe(true);
    expect(isSafeSvgHref("https://user:pass@evil.example/phish")).toBe(false);
    expect(isSafeSvgHref("https://evil.example/\u202Egpj.exe")).toBe(false);
    expect(isSafeSvgHref("https://evil.example/\u061Ctest")).toBe(false);
    expect(isSafeSvgHref("javascript:alert(1)")).toBe(false);

    mermaidMock.render.mockResolvedValue({
      svg: '<svg xmlns="http://www.w3.org/1999/xhtml"><text>bad</text></svg>',
    });
    render(<MermaidBlock code="graph TD; X-->Y;" />);
    await screen.findByText("语法待完善 · 已显示源码");
  });

  it("挂起渲染卸载后清理 sandbox 并于 4s 宽限期满后释放串行队列；宽幅 viewBox 保留固有宽度并钳制导出尺寸", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      mermaidMock.render.mockImplementation(async (_id, text) => {
        calls += 1;
        if (text.includes("HANG")) return new Promise<{ svg: string }>(() => {});
        return {
          svg: `<svg xmlns="${SVG_NS}" width="100%" style="max-width: 1200px;" viewBox="0 0 1200 400"><text>SECOND_OK</text></svg>`,
        };
      });
      const flush = async (ticks = 12) => {
        for (let i = 0; i < ticks; i += 1) await Promise.resolve();
      };

      const first = render(<MermaidBlock code="graph TD; HANG-->B;" />);
      await act(flush);
      expect(calls).toBe(1);
      expect(document.body.querySelectorAll(':scope > [aria-hidden="true"]')).toHaveLength(1);

      first.unmount();
      await act(flush);
      expect(document.body.querySelectorAll(':scope > [aria-hidden="true"]')).toHaveLength(0);

      const { container } = render(<MermaidBlock code="graph LR; OK-->B;" />);
      await act(flush);
      // 4s 宽限期内队列保持锁定，不被卸载后的挂起 render 并发抢跑。
      expect(calls).toBe(1);
      expect(screen.queryByText("SECOND_OK")).toBeNull();

      await act(async () => {
        vi.advanceTimersByTime(3_999);
        await flush();
      });
      expect(calls).toBe(1);

      await act(async () => {
        vi.advanceTimersByTime(1);
        await flush();
      });
      expect(calls).toBe(2);
      expect(screen.getByText("SECOND_OK")).toBeTruthy();
      const svg = container.querySelector('[class*="canvas"] svg')!;
      expect(svg.getAttribute("width")).toBe("1200");
      expect(svg.getAttribute("style")).toBeNull();

      const huge = new DOMParser().parseFromString(
        `<svg xmlns="${SVG_NS}" viewBox="0 0 100000000 50000000"><rect width="10" height="10"/></svg>`,
        "image/svg+xml",
      ).documentElement;
      const decodedHuge = atob(
        svgElementToDataUrl(huge).replace(/^data:image\/svg\+xml;base64,/, ""),
      );
      expect(decodedHuge).toContain('width="8192"');
      expect(decodedHuge).toContain('height="4096"');
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("Mermaid 对比度修正回归", () => {
  it("支持具名色/hsl、尊重 !important 与祖先 opacity、亮暗双模式救援并覆写 height=100% 导出", () => {
    expect(parseCssColor("white")).toEqual([255, 255, 255]);
    expect(parseCssColor("black")).toEqual([0, 0, 0]);
    const hslRed = parseCssColor("hsl(0, 100%, 50%)");
    expect(hslRed?.map((n) => Math.round(n))).toEqual([255, 0, 0]);
    expect(parseCssColor("hsla(120, 100%, 50%, 0)")).toBeNull();

    const svg = new DOMParser().parseFromString(
      `<svg xmlns="${SVG_NS}" viewBox="0 0 240 120" width="100%" height="100%">
        <g class="node">
          <rect style="fill:white !important;fill:black" />
          <text id="imp" fill="white">重要白底</text>
        </g>
        <g opacity="0.1">
          <g class="node">
            <rect fill="white" />
            <text id="dim" fill="#ececee">透明浅层</text>
          </g>
        </g>
        <g class="node">
          <rect fill="#1e293b" />
          <text id="light-dark" fill="#0f172a">深底黑字</text>
        </g>
        <g><rect style="fill:#111111; fill: #fef08a !important"/><text id="last-imp">无内联文字</text></g>
      </svg>`,
      "image/svg+xml",
    ).documentElement;

    fixMermaidDarkContrast(svg);
    expect(svg.querySelector("#imp")?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(svg.querySelector("#dim")?.getAttribute("fill")).toBe("#ececee");
    const lastImp = svg.querySelector("#last-imp")!;
    expect(lastImp.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    expect(lastImp.getAttribute("style")).toContain("fill:rgb(24, 24, 27) !important");

    fixMermaidContrast(svg, false);
    expect(svg.querySelector("#light-dark")?.getAttribute("fill")).toBe("rgb(236, 236, 238)");

    const xml = atob(svgElementToDataUrl(svg).replace("data:image/svg+xml;base64,", ""));
    expect(xml).toContain('width="240"');
    expect(xml).toContain('height="120"');
  });

  it("真实挂载 DOM 后按 getComputedStyle 读取暗色 sequenceDiagram actor 填充", async () => {
    const origGetComputedStyle = window.getComputedStyle.bind(window);
    vi.spyOn(window, "getComputedStyle").mockImplementation((el: Element) => {
      if (el.tagName.toLowerCase() === "rect" && el.classList.contains("actor")) {
        return {
          ...origGetComputedStyle(el),
          fill: "rgb(31, 32, 32)",
          fillOpacity: "1",
          opacity: "1",
        } as CSSStyleDeclaration;
      }
      return origGetComputedStyle(el);
    });

    mermaidMock.render.mockResolvedValue({
      svg: `<svg id="mmd-seq" xmlns="${SVG_NS}">
        <style>.actor{fill:#1f2020;}</style>
        <g>
          <rect class="actor" fill="#eaeaea" width="100" height="40"/>
          <text class="actor" fill="#d3d3d3"><tspan>Hub</tspan></text>
        </g>
      </svg>`,
    });

    document.documentElement.dataset.theme = "dark";
    const { container } = render(<MermaidBlock code="sequenceDiagram\nHub->>Link: ping" />);
    await screen.findByText("Hub");
    expect(container.querySelector("tspan")?.getAttribute("style") ?? "").not.toContain(
      "rgb(24, 24, 27)",
    );
  });
});

it("MermaidBlock 对超出 MAX_SVG_SANITIZE_NODES 的 SVG 降级显示源码而非空 svg 壳", async () => {
  const bombSvg = `<svg xmlns="${SVG_NS}">${"<rect/>".repeat(MAX_SVG_SANITIZE_NODES + 1)}</svg>`;
  mermaidMock.render.mockResolvedValue({ svg: bombSvg });

  const { container } = render(<MermaidBlock code="graph TD; A-->B;" />);
  await screen.findByText("语法待完善 · 已显示源码");
  expect(container.querySelector('[class*="canvas"]')).toBeNull();
});

it("sanitizeSvgTree 仅允许 <a> 使用外部 https href，其余 SVG 元素仅允许 #fragment", () => {
  const markup = [
    `<svg id="mmd-href" xmlns="${SVG_NS}" xmlns:xlink="http://www.w3.org/1999/xlink">`,
    `<a id="ok-a" href="https://example.com/doc"><text>ok</text></a>`,
    `<filter id="f1" href="https://evil.test/f.svg" xlink:href="https://evil.test/f2.svg"/>`,
    `<pattern id="p1" href="https://evil.test/p.svg"/>`,
    `<linearGradient id="g1" href="#baseGrad" xlink:href="https://evil.test/g.svg"/>`,
    `<textPath id="tp1" href="#path1" xlink:href="https://evil.test/t.svg">t</textPath>`,
    `<mpath id="mp1" href="https://evil.test/m.svg"/>`,
    `<cursor id="c1" href="https://evil.test/c.svg"/>`,
    `</svg>`,
  ].join("");
  const svg = new DOMParser().parseFromString(markup, "image/svg+xml").documentElement;
  expect(sanitizeSvgTree(svg, "mmd-href")).toBe(true);
  expect(svg.querySelector("#ok-a")?.getAttribute("href")).toBe("https://example.com/doc");
  expect(svg.querySelector("#f1")?.getAttribute("href")).toBeNull();
  expect(svg.querySelector("#f1")?.getAttribute("xlink:href")).toBeNull();
  expect(svg.querySelector("#p1")?.getAttribute("href")).toBeNull();
  expect(svg.querySelector("#g1")?.getAttribute("href")).toBe("#baseGrad");
  expect(svg.querySelector("#g1")?.getAttribute("xlink:href")).toBeNull();
  expect(svg.querySelector("#tp1")?.getAttribute("href")).toBe("#path1");
  expect(svg.querySelector("#tp1")?.getAttribute("xlink:href")).toBeNull();
  expect(svg.querySelector("#mp1")?.getAttribute("href")).toBeNull();
  expect(svg.querySelector("#c1")?.getAttribute("href")).toBeNull();
});
