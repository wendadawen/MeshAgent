import react from "@vitejs/plugin-react";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";

// PDF 字体、CMap 与解码器随应用离线打包，移动端不依赖 CDN。
const pdfResources = ["cmaps", "standard_fonts", "wasm", "iccs"];
const pdfRoot = fileURLToPath(new URL("./node_modules/pdfjs-dist/", import.meta.url));

// MeshAgent 共享前端构建配置（直接打包即网页版，桌面与移动端原生壳直接内嵌本产物）
export default defineConfig({
  plugins: [
    react(),
    {
      name: "mesh-pdf-assets",
      generateBundle() {
        for (const directory of pdfResources) {
          for (const file of readdirSync(join(pdfRoot, directory), { withFileTypes: true })) {
            if (!file.isFile()) continue;
            this.emitFile({
              type: "asset",
              fileName: `pdfjs/${directory}/${file.name}`,
              source: readFileSync(join(pdfRoot, directory, file.name)),
            });
          }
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
    // 跳过对 200+ 离线 PDF/WASM 资源的重复 gzip 体积统计，缩短每次前端打包耗时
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
});
