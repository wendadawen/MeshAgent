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
  },
});
