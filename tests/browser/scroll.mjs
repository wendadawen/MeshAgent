import assert from "node:assert/strict";

export async function box(item) {
  return item.evaluateHandle((el) => {
    for (let p = el.parentElement; p; p = p.parentElement)
      if (/^(auto|scroll)$/.test(getComputedStyle(p).overflowY) && p.scrollHeight > p.clientHeight)
        return p;
    throw new Error("未找到滚动区");
  });
}
export async function paint(p) {
  await p.evaluate(
    () =>
      new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))),
  );
}
async function bottom(p, el) {
  await p.waitForFunction(
    (el) => el.scrollHeight > el.clientHeight && el.scrollTop === el.scrollHeight - el.clientHeight,
    el,
  );
}
// 以真实文字的首个矩形为锚点，忽略日期分隔符、按钮和虚拟占位。
export async function anchor(el, top) {
  return el.evaluate((scroller, pos) => {
    if (pos !== undefined) scroller.scrollTop = pos;
    const bounds = scroller.getBoundingClientRect();
    const walker = document.createTreeWalker(scroller, NodeFilter.SHOW_TEXT);
    while (walker.nextNode()) {
      const node = walker.currentNode;
      if (!/^历史(回答|问题)/.test(node.data)) continue;
      const r = new Range();
      r.selectNodeContents(node);
      const { top, bottom } = r.getBoundingClientRect();
      if (top >= bounds.top && bottom <= bounds.bottom) return { text: node.data, top };
    }
    throw new Error("阅读区内没有历史文字");
  }, top);
}
export async function readUp(p, el) {
  await p.waitForFunction((el) => {
    const r = el.getBoundingClientRect();
    return (
      el.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2)) &&
      !document.getAnimations().some((a) => a.transitionProperty === "transform")
    );
  }, el);
  const { x, y, width, height } = await el.boundingBox();
  await p.mouse.move(x + width / 2, y + height / 2);
  const start = await el.evaluate((e) => e.scrollTop);
  await p.mouse.wheel(0, -Math.round(height * 3));
  await p.waitForFunction(({ el, start }) => el.scrollTop < start - el.clientHeight * 2, {
    el,
    start,
  });
  await paint(p);
  return anchor(el);
}
export async function scrolling(d, m, send) {
  const p = d.page;
  const last = p.getByText(/^历史回答 220/);
  await last.waitFor();
  const el = await box(last);
  await bottom(p, el);
  const block = "\n\n" + Array.from({ length: 10 }, (_, i) => "新增行 " + i).join("\n\n");
  await send(
    p,
    "[steps]起点|[ask_question]|" +
      block +
      "\n\n跟随结束|[ask_question]|阅读时新增" +
      block +
      "\n\n全部结束",
  );
  const choice = p.getByRole("button", { name: "方案A" });
  await choice.waitFor();
  await bottom(p, el);
  const old = await el.evaluate((e) => e.scrollTop);
  await choice.click();
  await p.locator("[data-part-id]").getByText("跟随结束", { exact: true }).waitFor();
  await bottom(p, el);
  assert.ok((await el.evaluate((e) => e.scrollTop)) > old);
  const before = await readUp(p, el);
  const {
    questions: [q],
  } = await m.command({ type: "list_pending" });
  await m.command({
    type: "respond_question",
    session_id: q.session_id,
    question_id: q.id,
    answer: [{ item_id: q.items[0].id, option_ids: [], text: "继续" }],
  });
  await p.getByRole("button", { name: "发送", exact: true }).waitFor();
  await paint(p);
  assert.deepEqual(await anchor(el), before);
  const near = await el.evaluate((e) => {
    e.scrollTop = 320;
    return e.scrollTop;
  });
  assert.equal(near, 320);
  await paint(p);
  const earlier = d.wait("get_session_history");
  const first = await anchor(el, 100);
  await earlier;
  await p.waitForFunction((el) => el.scrollTop > 320, el);
  await paint(p);
  // 前插后文档坐标有小数，DPR 1 的 Chromium 只能滚到整数。必须恰好在最近可达位置。
  const after = await anchor(el);
  assert.equal(after.text, first.text);
  const offset = await el.evaluate((e) => e.scrollTop);
  assert.equal(offset, Math.round(offset + after.top - first.top));
  await p.getByRole("button", { name: /回到底部|查看新消息/ }).click();
  await bottom(p, el);
  await p.locator("[data-part-id]").getByText("全部结束", { exact: true }).waitFor();
}
