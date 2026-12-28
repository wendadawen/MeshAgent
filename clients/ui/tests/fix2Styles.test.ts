import fs from "node:fs";
import path from "node:path";
import { describe, expect, it } from "vitest";

const readStyle = (rel: string) => fs.readFileSync(path.resolve(__dirname, "../src", rel), "utf8");

describe("全局令牌、高对比度与减弱动效规范 (V50-339 / V50-494 / V50-718 / V50-719 / V50-721 / V50-723)", () => {
  it("tokens.css 保持触屏输入字号与正文一致、z-index 层级不冲突且 --top-h 随 --fz 缩放", () => {
    const tokens = readStyle("styles/tokens.css");
    expect(tokens).toMatch(/--fs-input-touch:\s*var\(--fs-body\);/);
    expect(tokens).toMatch(/--top-h:\s*max\(48px,\s*calc\(48px \* var\(--fz\)\)\);/);

    const zValues = new Map<string, number>();
    for (const m of tokens.matchAll(/(--z-[a-z-]+):\s*(\d+);/g)) {
      zValues.set(m[1]!, Number(m[2]));
    }
    expect(zValues.get("--z-dock")).not.toBe(zValues.get("--z-panel-inline"));
    expect(zValues.get("--z-side")).not.toBe(zValues.get("--z-web-overlay"));
    expect(new Set(zValues.values()).size).toBe(zValues.size);

    const chatCss = readStyle("views/chat/ChatView.module.css");
    expect(chatCss).toMatch(
      /@media\s*\(max-height:\s*560px\)[\s\S]*padding-top:\s*var\(--space-2\)/,
    );

    const timingCss = readStyle("views/chat/TurnTiming.module.css");
    expect(timingCss).toMatch(/\.ago\s*\{[^}]*color:\s*var\(--git-pink\);/s);

    // 全局提示条与主题同色系（浅色亮白浮卡、暗色深石墨浮卡），不再使用反色黑框/白砖。
    expect(tokens).toMatch(/--color-toast-bg:\s*rgba\(255,\s*255,\s*255,\s*0\.94\);/);
    expect(tokens).toMatch(/--color-toast-bg:\s*rgba\(31,\s*31,\s*35,\s*0\.94\);/);
    expect(tokens).toMatch(/--color-toast-border:/);
  });

  it("reset.css 包含 scroll-behavior: auto 与 forced-colors: active 全套适配", () => {
    const reset = readStyle("styles/reset.css");
    expect(reset).toMatch(
      /@media\s*\(prefers-reduced-motion:\s*reduce\)[\s\S]*scroll-behavior:\s*auto\s*!important/,
    );
    expect(reset).toMatch(/@media\s*\(forced-colors:\s*active\)/);
    expect(reset).toContain('[role="switch"]');
    expect(reset).toContain("outline: 2px solid Highlight !important;");
  });

  it("核心组件 CSS 不再使用 outline: none 抹除强制高对比度焦点环", () => {
    const files = [
      "components/controls.module.css",
      "components/Select.module.css",
      "components/SearchableSelect.module.css",
      "components/ToolCard.module.css",
      "components/InlineSearchBar.module.css",
      "components/MarkdownCodeBlock.module.css",
      "components/DecisionCards.module.css",
      "components/ImageAttachments.module.css",
    ];
    for (const f of files) {
      expect(readStyle(f), f).not.toMatch(/outline:\s*none;/);
    }
  });
});
