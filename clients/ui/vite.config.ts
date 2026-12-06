import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

// MeshAgent 共享前端构建配置（直接打包即网页版，桌面与移动端原生壳直接内嵌本产物）
export default defineConfig({
  plugins: [react()],
  server: {
    port: 1420,
    strictPort: true,
  },
  build: {
    outDir: "dist",
    emptyOutDir: true,
    rollupOptions: {
      output: {
        // 将大体积第三方依赖拆为独立分包，利于浏览器缓存并避免主包过大
        manualChunks(id) {
          if (!id.includes("node_modules")) return undefined;
          if (id.includes("katex")) {
            return "katex";
          }
          if (id.includes("highlight.js") || id.includes("lowlight") || id.includes("rehype-highlight")) {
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
