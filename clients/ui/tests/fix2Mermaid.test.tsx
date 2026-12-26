import { cleanup, render, screen, waitFor } from "@testing-library/react";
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
import { isSafeSvgHref } from "../src/components/mermaidSanitize";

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

describe("Mermaid 安全清洗与渲染队列 (V50-195 / V50-232 / V50-311 / V50-344 / V50-347 / V50-969 / V50-974)", () => {
  it("阻断 position/inset/z-index UI 覆盖属性、:has()、-moz-element() 与 SMIL discard", async () => {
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

    mermaidMock.render.mockResolvedValue({
      svg: `<svg id="app" xmlns="${SVG_NS}"><style>svg { display: none; }</style><discard begin="1s"/><text>安全图</text></svg>`,
    });
    const { container } = render(<MermaidBlock code="graph TD; A-->B;" />);
    await screen.findByText("安全图");
    const svg = container.querySelector('[class*="canvas"] svg');
    expect(svg?.getAttribute("id")).toMatch(/^mmd-/);
    expect(svg?.getAttribute("id")).not.toBe("app");
    expect(container.querySelector("discard")).toBeNull();
    expect(container.querySelector("style")?.textContent).not.toContain("#app");
  });

  it("SVG href 阻断内嵌凭证 URL 与 BiDi 控制字符", () => {
    expect(isSafeSvgHref("https://example.com/docs")).toBe(true);
    expect(isSafeSvgHref("#node-1")).toBe(true);
    expect(isSafeSvgHref("https://user:pass@evil.example/phish")).toBe(false);
    expect(isSafeSvgHref("https://evil.example/\u202Egpj.exe")).toBe(false);
    expect(isSafeSvgHref("https://evil.example/\u061Ctest")).toBe(false);
    expect(isSafeSvgHref("javascript:alert(1)")).toBe(false);
  });

  it("挂起渲染卸载后立即清理 sandbox 并释放串行队列", async () => {
    let calls = 0;
    mermaidMock.render.mockImplementation(async (_id, text) => {
      calls += 1;
      if (text.includes("HANG")) {
        return new Promise<{ svg: string }>(() => {});
      }
      return { svg: `<svg xmlns="${SVG_NS}"><text>SECOND_OK</text></svg>` };
    });

    const first = render(<MermaidBlock code="graph TD; HANG-->B;" />);
    await waitFor(() => expect(calls).toBe(1));
    expect(document.body.querySelectorAll(':scope > [aria-hidden="true"]').length).toBe(1);

    first.unmount();
    await waitFor(() => {
      expect(document.body.querySelectorAll(':scope > [aria-hidden="true"]').length).toBe(0);
    });

    render(<MermaidBlock code="graph TD; OK-->B;" />);
    await screen.findByText("SECOND_OK");
    expect(calls).toBe(2);
  });

  it("窄屏下宽幅 viewBox 保留固有宽度以支持横向滚动并钳制超大导出尺寸", async () => {
    mermaidMock.render.mockResolvedValue({
      svg: `<svg xmlns="${SVG_NS}" width="100%" style="max-width: 1200px;" viewBox="0 0 1200 400"><text>WIDE</text></svg>`,
    });
    const { container } = render(<MermaidBlock code="graph LR; A-->B;" />);
    await screen.findByText("WIDE");
    const svg = container.querySelector('[class*="canvas"] svg')!;
    expect(svg.getAttribute("width")).toBe("1200");
    expect(svg.getAttribute("style")).toBeNull();

    const huge = new DOMParser().parseFromString(
      `<svg xmlns="${SVG_NS}" viewBox="0 0 100000000 50000000"><rect width="10" height="10"/></svg>`,
      "image/svg+xml",
    ).documentElement;
    const dataUrl = svgElementToDataUrl(huge);
    const decoded = atob(dataUrl.replace(/^data:image\/svg\+xml;base64,/, ""));
    expect(decoded).toContain('width="8192"');
    expect(decoded).toContain('height="4096"');
  });
});

describe("Mermaid 对比度修正 (V50-198 / V50-199 / V50-200 / V50-265 / S2-88)", () => {
  it("支持具名色与 hsl/hsla 解析", () => {
    expect(parseCssColor("white")).toEqual([255, 255, 255]);
    expect(parseCssColor("black")).toEqual([0, 0, 0]);
    const hslRed = parseCssColor("hsl(0, 100%, 50%)");
    expect(hslRed).not.toBeNull();
    expect(Math.round(hslRed![0])).toBe(255);
    expect(Math.round(hslRed![1])).toBe(0);
    expect(Math.round(hslRed![2])).toBe(0);
    expect(parseCssColor("hsla(120, 100%, 50%, 0)")).toBeNull();
  });

  it("readStyleOrAttr 尊重 !important 优先级且不忽略祖先 <g opacity>", () => {
    const svg = new DOMParser().parseFromString(
      `<svg xmlns="${SVG_NS}">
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
      </svg>`,
      "image/svg+xml",
    ).documentElement;

    fixMermaidDarkContrast(svg);
    expect(svg.querySelector("#imp")?.getAttribute("fill")).toBe("rgb(24, 24, 27)");
    // 祖先 opacity=0.1 后白底合成暗画布仍是深色，不应将浅字反转为黑字
    expect(svg.querySelector("#dim")?.getAttribute("fill")).toBe("#ececee");

    // 亮色模式下显式深底黑字也得到救援
    fixMermaidContrast(svg, false);
    expect(svg.querySelector("#light-dark")?.getAttribute("fill")).toBe("rgb(236, 236, 238)");
  });

  it("真实挂载 DOM 后按 getComputedStyle 读取暗色 sequenceDiagram actor 填充而非回退 #eaeaea", async () => {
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

    const tspan = container.querySelector("tspan");
    expect(tspan?.getAttribute("style") ?? "").not.toContain("rgb(24, 24, 27)");
    delete document.documentElement.dataset.theme;
  });
});
