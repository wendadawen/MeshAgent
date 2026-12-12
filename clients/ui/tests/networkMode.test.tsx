import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { createMockBridge } from "../src/bridge/mock";
import { startConnection } from "../src/state/connection";
import { useMesh } from "../src/state/store";
import { NetworkPage } from "../src/views/settings/HubPages";
import { ConnBanner } from "../src/views/ConnBanner";

afterEach(cleanup);

it("仅中继无地址不会偷偷直连；断网时可在本机切回自动并保留草稿", async () => {
  const bridge = createMockBridge();
  const stop = startConnection(bridge);
  try {
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    useMesh.setState({ drafts: { s: { text: "未提交", images: [] } } });
    render(
      <>
        <NetworkPage />
        <ConnBanner />
      </>,
    );
    fireEvent.click(screen.getByRole("radio", { name: "仅中继" }));
    await screen.findByText("未配置中继地址");
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("disconnected"));
    expect((await bridge.listHubs())[0]?.networkMode).toBe("relay_only");
    fireEvent.click(screen.getByRole("button", { name: "切回自动" }));
    await waitFor(() => expect(useMesh.getState().connection.state).toBe("connected"));
    expect((await bridge.listHubs())[0]?.networkMode).toBe("auto");
    expect(useMesh.getState().drafts.s?.text).toBe("未提交");
  } finally {
    stop();
  }
});
