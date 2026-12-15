import react from "@vitejs/plugin-react";
import { cpSync, mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { defineConfig } from "vite";

// PDF 字体、CMap 与解码器随应用离线打包，移动端不依赖 CDN；
// 通过 closeBundle 直接复制而非经 Rollup 逐个 emitFile，跳过 170+ 静态资产的打包管线开销。
const pdfResources = ["cmaps", "standard_fonts", "wasm", "iccs"];
const require = createRequire(import.meta.url);
const pdfRoot = dirname(require.resolve("pdfjs-dist/package.json"));

// MeshAgent 共享前端构建配置（直接打包即网页版，桌面与移动端原生壳直接内嵌本产物）
export default defineConfig(() => {
  let resolvedOutDir = "";
  return {
    plugins: [
      react(),
      {
        // 现代桌面/移动 WebView 均原生支持 woff2，剔除字体样式中兼容 IE 的 .woff/.ttf 回退声明，
        // 直接从构建产物与双端安装包中省去 ~1.27 MB 冗余字体文件。
        name: "mesh-woff2-only-fonts",
        enforce: "pre",
        transform(code, id) {
          if (!id.endsWith(".css")) return null;
          if (!id.includes("katex") && !id.includes("@fontsource")) return null;
          const cleaned = code.replace(
            /,\s*url\([^)]+\.(?:woff|ttf)\)\s*format\(["'](?:woff|truetype)["']\)/g,
            "",
          );
          return cleaned === code ? null : { code: cleaned, map: null };
        },
      },
      {
        name: "mesh-pdf-assets",
        configResolved(config) {
          resolvedOutDir = isAbsolute(config.build.outDir)
            ? config.build.outDir
            : resolve(config.root, config.build.outDir);
        },
        closeBundle() {
          const destBase = join(resolvedOutDir, "pdfjs");
          mkdirSync(destBase, { recursive: true });
          for (const directory of pdfResources) {
            cpSync(join(pdfRoot, directory), join(destBase, directory), { recursive: true });
          }
        },
      },
    ],
  server: {
    port: 1420,
    strictPort: true,
  },
  worker: { format: "es" },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    // 跳过对静态资源与大体积分包的重复 gzip 体积统计，缩短每次前端打包耗时
    reportCompressedSize: false,
    rollupOptions: {
      output: {
        // 将大体积第三方依赖拆为独立分包，利于浏览器缓存并避免主包过大
        manualChunks(id) {
          if (!id.includes("node_modules")) return undefined;
          if (id.includes("katex") && !id.includes("rehype-katex")) {
            return "katex";
          }
          if (
            id.includes("highlight.js") ||
            id.includes("lowlight") ||
            id.includes("rehype-highlight")
          ) {
            return "highlight";
          }
          if (
            id.includes("react-markdown") ||
            id.includes("remark-") ||
            id.includes("rehype-") ||
            id.includes("micromark") ||
            id.includes("mdast-") ||
            id.includes("hast-") ||
            id.includes("unist-") ||
            id.includes("vfile")
          ) {
            return "markdown";
          }
          if (id.includes("/react/") || id.includes("/react-dom/") || id.includes("/scheduler/")) {
            return "react";
          }
          return undefined;
        },
      },
    },
    },
  };
});
