import assert from "node:assert/strict";

export async function box(item) {
  return item.evaluateHandle((el) => {
    for (let p = el.parentElement; p; p = p.parentElement)
      if (/^(auto|scroll)$/.test(getComputedStyle(p).overflowY) && p.scrollHeight > p.clientHeight)
        return p;
    throw new Error("未找到滚动区");
  });
}
/** 手指从 `from` 横滑到 `to`，`halfway` 在滑到一半、手指还按着时执行；`gap` 为每步间隔（秒），决定快慢。 */
export async function slide(p, from, to, { y = 400, gap = 0.06, halfway } = {}) {
  const cdp = await p.context().newCDPSession(p);
  let timestamp = Date.now() / 1000;
  const touch = (type, x) =>
    cdp.send("Input.dispatchTouchEvent", {
      type,
      timestamp: (timestamp += gap),
      touchPoints: x === undefined ? [] : [{ x, y }],
    });
  await touch("touchStart", from);
  for (let i = 1; i <= 6; i++) {
    await touch("touchMove", from + ((to - from) * i) / 6);
    if (i === 3) await halfway?.();
  }
  await touch("touchEnd");
  await cdp.detach();
}
export async function paint(p) {
  await p.evaluate(
    () =>
      new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))),
  );
}
export async function bottom(p, el) {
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
/** 同一段文字还在原处。上方高度带小数而 DPR 1 的 scrollTop 只能取整，最多差半个像素。 */
export async function steady(el, before) {
  const after = await anchor(el);
  assert.equal(after.text, before.text);
  assert.ok(
    Math.abs(after.top - before.top) <= 0.5,
    `${before.text} 偏移 ${after.top - before.top}`,
  );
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
  const answer = async (text) => {
    const {
      questions: [q],
    } = await m.command({ type: "list_pending" });
    await m.command({
      type: "respond_question",
      session_id: q.session_id,
      question_id: q.id,
      answer: [{ item_id: q.items[0].id, option_ids: [], text }],
    });
  };
  const more = [1, 2, 3].map((i) => "阅读时新增 " + i);
  await send(
    p,
    [
      "[steps]起点",
      "[ask_question]",
      block + "\n\n跟随结束",
      ...more.flatMap((title) => ["[ask_question]", "\n\n" + title + block]),
      "\n\n全部结束",
    ].join("|"),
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
  // 连续多轮输出都和最初的位置比，偏移一旦累积就会超过 1 像素。
  for (const title of more) {
    await choice.waitFor();
    await answer("继续");
    await p.locator("[data-part-id]").getByText(title, { exact: true }).waitFor();
    await paint(p);
    await steady(el, before);
  }
  await p.getByRole("button", { name: "发送", exact: true }).waitFor();
  await paint(p);
  await steady(el, before);
  // 像拖滚动条一样一下跳到顶部附近，落点还没挂载。历史页先扣住，等内容挂上再取样。
  const release = d.hold("get_session_history");
  await el.evaluate((e) => (e.scrollTop = 320));
  await p.getByText("加载更早消息…").waitFor({ state: "attached" });
  await paint(p);
  const first = await anchor(el);
  release();
  await p.getByText("加载更早消息…").waitFor({ state: "detached" });
  await paint(p);
  await steady(el, first);
  assert.ok((await el.evaluate((e) => e.scrollTop)) > 320);
  await p.getByRole("button", { name: /回到底部|查看新消息/ }).click();
  await bottom(p, el);
  await p.locator("[data-part-id]").getByText("全部结束", { exact: true }).waitFor();
}
/** 经 CDP 发真实触摸：手指按住向下拖（看更早内容），停稳再抬手，不带惯性。逐帧盯住同一段文字。 */
export async function swipe(p, el, halfway) {
  const distance = 300;
  const steps = 12;
  // 直接盯住节点：底部那一屏是本轮输出，文字有重复。
  const watch = await el.evaluateHandle((scroller) => {
    const bounds = scroller.getBoundingClientRect();
    const walker = document.createTreeWalker(scroller, NodeFilter.SHOW_TEXT);
    const range = new Range();
    let node;
    while ((node = walker.nextNode())) {
      if (!node.data.trim() || !node.parentElement.closest("[data-entry-key]")) continue;
      range.selectNodeContents(node);
      const { top, bottom } = range.getBoundingClientRect();
      if (top >= bounds.top && bottom <= bounds.bottom) break;
    }
    if (!node) throw new Error("阅读区内没有文字");
    const watch = { text: node.data, tops: [], on: true };
    const frame = () => {
      watch.tops.push(node.isConnected ? range.getBoundingClientRect().top : null);
      if (watch.on) requestAnimationFrame(frame);
    };
    frame();
    return watch;
  });
  const cdp = await p.context().newCDPSession(p);
  const touch = (type, y) =>
    cdp.send("Input.dispatchTouchEvent", {
      type,
      touchPoints: y === undefined ? [] : [{ x: 195, y }],
    });
  await touch("touchStart", 200);
  for (let i = 1; i <= steps; i++) {
    await touch("touchMove", 200 + (distance * i) / steps);
    await paint(p);
    if (i === steps / 2) await halfway?.();
  }
  await p.waitForTimeout(100);
  await touch("touchMove", 200 + distance);
  await touch("touchEnd");
  await paint(p);
  const { text, tops } = await watch.evaluate((w) => ((w.on = false), w));
  await cdp.detach();
  assert.ok(!tops.includes(null), "盯住的文字被卸载");
  const moves = tops.slice(1).map((top, i) => top - tops[i]);
  // 只能跟着手指向下走：不回弹，一帧最多走两步。
  assert.ok(
    moves.every((d) => d >= -1 && d <= (distance / steps) * 2 + 1),
    `${text} 逐帧位移 ${moves.filter(Boolean).join(" ")}`,
  );
  // 浏览器起滚前会吃掉一小段触摸阈值。
  const total = tops.at(-1) - tops[0];
  assert.ok(total > distance - 30 && total <= distance + 1, `${text} 共移动 ${total}`);
}
