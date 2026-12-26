// task-049：Items 页「清理失败 → 展示占用进程 → 关闭并重试」的交互回归用例。
//
// 为什么放在组件级：本机测试会话里 WebView2 渲染进程起不来（无活动桌面，
// 详见 docs/test-reports/049-test-report.md 的 L3/L4 环境限制），CDP 与截图都
// 拿不到，GUI 点击路径只能用 jsdom 固化。覆盖任务书 C8–C12 的 DOM 行为：
//   C8/C9  接住 ExecuteSummary、失败明细（路径 + 原因 + 占用进程）；
//   C10    confirm 文案含进程清单与「未保存的数据可能丢失」，取消不调命令；
//   C11    重试后绿条 + 受保护进程提示；
//   C12    三态互斥（预览中重试按钮禁用）。
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, fireEvent, cleanup, act, within } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import Items from "./Items";
import type { FullScanResult } from "./Dashboard";

// task-060：Items 现在会 listen("shutdown://progress") 显示关闭进度，
// jsdom 里没有 Tauri 事件通道，必须打桩。
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));
import { listen } from "@tauri-apps/api/event";
const mockedListen = vi.mocked(listen);

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const mockedInvoke = vi.mocked(invoke);

const ROWS = [
  {
    id: 1,
    path: "C:\\Temp\\locked.txt",
    sizeBytes: 12,
    moduleCode: "A",
    sessionId: 1,
    riskLevel: "L2",
  },
];

/** 信封成功包装（与 engine::ipc::Envelope 对齐）。 */
const ok = (data: unknown) => ({ code: 0, message: "ok", data });

/** task-052 G2：cleanup_list_pending 的分页响应 shape（PendingPage）。 */
const pageOf = (items: unknown[], total: number, page = 1, pageSize = 100) =>
  ok({ items, total, page, pageSize });

/** cleanup_execute：1 项失败，占用进程 notepad.exe。 */
const SUMMARY_FAILED = {
  results: [
    {
      itemId: 1,
      path: "C:\\Temp\\locked.txt",
      deleted: false,
      bytesFreed: 0,
      error: "FILE_IN_USE: C:\\Temp\\locked.txt",
      lockingProcesses: [{ pid: 1234, appName: "notepad.exe", serviceName: null }],
    },
  ],
  deletedCount: 0,
  failedCount: 1,
  bytesFreedTotal: 0,
};

/** issue #53：cleanup_dry_run 成功响应（带一次性预演凭证）。 */
const DRY_OK = ok({
  totalItems: 1,
  totalBytes: 12,
  breakdown: [{ moduleCode: "A", category: "test", bytes: 12 }],
  blockedByL3: [],
  dryRunToken: "tok-default",
});

/** issue #59：无占用预检默认响应（老用例不受影响）。 */
const EMPTY_PREFLIGHT = ok({
  totalItems: 0,
  occupiedItems: [],
  occupiedItemIds: [],
  remainingItemIds: [],
  allOccupied: false,
  refusedProcesses: [],
});

/** cleanup_retry_locked：关掉 notepad、删除成功，另有 explorer 被护栏拒绝。 */
const RETRY_RESP = {
  shutdown: {
    closed: [{ pid: 1234, appName: "notepad.exe", serviceName: null }],
    refused: [{ pid: 4321, appName: "explorer.exe", reason: "protected process" }],
  },
  summary: {
    results: [
      {
        itemId: 1,
        path: "C:\\Temp\\locked.txt",
        deleted: true,
        bytesFreed: 12,
        error: null,
        lockingProcesses: [],
      },
    ],
    deletedCount: 1,
    failedCount: 0,
    bytesFreedTotal: 12,
  },
};

/** close-experience-copy：mixed fail-closed——有受保护进程，后端整批不关（closed=[]、refused 非空、仍失败）。 */
const MIXED_FAIL_CLOSED_RESP = {
  shutdown: {
    closed: [],
    refused: [{ pid: 4321, appName: "explorer.exe", reason: "protected process" }],
  },
  summary: {
    results: [
      {
        itemId: 1,
        path: "C:\\Temp\\locked.txt",
        deleted: false,
        bytesFreed: 0,
        error: "文件被占用",
        lockingProcesses: [{ pid: 4321, appName: "explorer.exe", serviceName: null }],
      },
    ],
    deletedCount: 0,
    failedCount: 1,
    bytesFreedTotal: 0,
  },
};

function mockInvoke(overrides: Record<string, () => Promise<unknown>> = {}) {
  mockedInvoke.mockImplementation(((cmd: string) => {
    if (overrides[cmd]) return overrides[cmd]();
    if (cmd === "cleanup_list_pending") return Promise.resolve(pageOf(ROWS, ROWS.length));
    if (cmd === "cleanup_preflight") return Promise.resolve(EMPTY_PREFLIGHT);
    if (cmd === "cleanup_dry_run") return Promise.resolve(DRY_OK);
    if (cmd === "cleanup_execute") return Promise.resolve(ok(SUMMARY_FAILED));
    if (cmd === "cleanup_retry_locked") return Promise.resolve(ok(RETRY_RESP));
    // task-057：默认偏好关闭，老用例不受影响。
    if (cmd === "get_prefs") return Promise.resolve(ok({ autoRestartOnClose: false }));
    return Promise.resolve(ok(null));
  }) as never);
}

/** 渲染并等首屏列表加载完。 */
async function renderLoaded() {
  const view = render(<Items />);
  await waitFor(() => expect(screen.getByText(/locked\.txt/)).toBeInTheDocument());
  return view;
}

/** 勾选第一行。 */
function selectFirstRow() {
  const cb = document.querySelector("tbody input[type=checkbox]") as HTMLInputElement;
  // ROWS 首行是 L2：勾选会弹二次确认；这里放行后清掉调用记录，
  // 避免影响后续「清理确认 / 重试确认」对 confirm 调用次数与文案的断言。
  const confirmMock = vi.mocked(window.confirm);
  confirmMock.mockReturnValue(true);
  fireEvent.click(cb);
  confirmMock.mockClear();
  confirmMock.mockReturnValue(false);
}

/** 点「清理已选」并放行清理确认框（测试可随后重置 confirm 返回值）。 */
function clickCleanupConfirming() {
  vi.mocked(window.confirm).mockReturnValue(true);
  fireEvent.click(screen.getByText("清理已选"));
}

beforeEach(() => {
  mockedInvoke.mockReset();
  mockInvoke();
  // task-060：默认「订阅成功但永不推送」，老用例行为不变。
  mockedListen.mockReset();
  mockedListen.mockResolvedValue((() => {}) as never);
  // jsdom 没实现 confirm，必须显式打桩。
  vi.spyOn(window, "confirm").mockReturnValue(false);
});

afterEach(() => {
  // vitest 未开 globals，RTL 不会自动 cleanup，必须手动卸载上一个用例的树。
  cleanup();
  // 只还原 window.confirm 的 spy：vi.restoreAllMocks() 会把 vi.fn() 的实现也清掉，
  // 导致下一个用例的 invoke 返回 undefined（列表变空）。
  const c = window.confirm as unknown as { mockRestore?: () => void };
  if (typeof c.mockRestore === "function") c.mockRestore();
});

describe("Items 清理失败明细（C8/C9）", () => {
  it("失败项展示路径 + 原因 + 占用进程，并出现重试按钮", async () => {
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();

    await waitFor(() =>
      expect(screen.getByText(/清理完成：成功 0 项 \/ 失败 1 项/)).toBeInTheDocument(),
    );
    const body = document.body.textContent ?? "";
    expect(body).toContain("C:\\Temp\\locked.txt");
    expect(body).toContain("文件被占用");
    expect(body).toContain("notepad.exe (PID 1234)");
    expect(screen.getByText("关闭占用进程并重试")).toBeEnabled();
  });

  it("没有占用进程时不显示重试按钮", async () => {
    mockInvoke({
      cleanup_execute: () =>
        Promise.resolve(
          ok({
            results: [
              {
                itemId: 1,
                path: "C:\\Temp\\locked.txt",
                deleted: false,
                bytesFreed: 0,
                error: "PERMISSION_DENIED: C:\\Temp\\locked.txt",
                lockingProcesses: [],
              },
            ],
            deletedCount: 0,
            failedCount: 1,
            bytesFreedTotal: 0,
          }),
        ),
    });
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();

    await waitFor(() => expect(screen.getByText(/失败 1 项/)).toBeInTheDocument());
    expect(screen.queryByText("关闭占用进程并重试")).toBeNull();
  });
});

describe("confirm 二次确认（C10）", () => {
  it("文案含进程清单与数据丢失风险提示", async () => {
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    // 清掉「清理确认」的调用记录，只看重试二次确认。
    const confirmMock = vi.mocked(window.confirm);
    confirmMock.mockClear();
    confirmMock.mockReturnValue(true);
    fireEvent.click(screen.getByText("关闭占用进程并重试"));

    expect(confirmMock).toHaveBeenCalledTimes(1);
    const text = confirmMock.mock.calls[0][0] as string;
    expect(text).toContain("即将请求关闭以下进程");
    expect(text).toContain("notepad.exe (PID 1234)");
    expect(text).toContain("未保存的数据可能丢失");
    // close-experience-copy：提醒同一控制台内相关进程可能一并关闭。
    expect(text).toContain("同一控制台内的相关进程可能一并关闭");
  });

  it("取消后不调用 cleanup_retry_locked", async () => {
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    vi.mocked(window.confirm).mockReturnValue(false);
    fireEvent.click(screen.getByText("关闭占用进程并重试"));

    const called = mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_retry_locked");
    expect(called).toBe(false);
    // 按钮保持可点。
    expect(screen.getByText("关闭占用进程并重试")).toBeEnabled();
  });
});

describe("重试结果展示（C11）", () => {
  it("确认后展示绿条与受保护进程提示", async () => {
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(screen.getByText("关闭占用进程并重试"));

    await waitFor(() =>
      expect(screen.getByText("已关闭 1 个进程，重试成功 1 项")).toBeInTheDocument(),
    );
    const body = document.body.textContent ?? "";
    expect(body).toContain("以下进程受保护未关闭");
    expect(body).toContain("explorer.exe（protected process）");

    // 调用参数只带失败项 id。
    const call = mockedInvoke.mock.calls.find(([cmd]) => cmd === "cleanup_retry_locked");
    expect(call?.[1]).toEqual({ itemIds: [1] });
  });

  it("mixed fail-closed（closed=0 + 受保护进程）时结果条解释未关闭原因", async () => {
    mockInvoke({ cleanup_retry_locked: () => Promise.resolve(ok(MIXED_FAIL_CLOSED_RESP)) });
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(screen.getByText("关闭占用进程并重试"));

    // close-experience-copy：不能只显示「已关闭 0 个进程，仍失败 1 项」，必须解释原因。
    await waitFor(() =>
      expect(
        screen.getByText(/已关闭 0 个进程：因存在受保护进程，本次未关闭任何进程，仍失败 1 项/),
      ).toBeInTheDocument(),
    );
  });
});

describe("三态互斥（C12）", () => {
  it("预览进行中重试按钮禁用，预览结束后恢复", async () => {
    let releaseDryRun: (v: unknown) => void = () => {};
    let dryRunPending = false;
    mockInvoke({
      cleanup_dry_run: () => {
        if (!dryRunPending) return Promise.resolve(DRY_OK);
        return new Promise((resolve) => {
          releaseDryRun = resolve;
        });
      },
    });

    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    // 进入预览态（dry_run 挂起）。
    dryRunPending = true;
    selectFirstRow();
    fireEvent.click(screen.getByText("预览可清理项"));
    await waitFor(() => expect(screen.getByText("预览中…")).toBeInTheDocument());

    expect(screen.getByText("关闭占用进程并重试")).toBeDisabled();

    // 预览返回后恢复可点。
    releaseDryRun(
      ok({
        totalItems: 1,
        totalBytes: 12,
        breakdown: [],
        blockedByL3: [],
        dryRunToken: "tok-preview",
      }),
    );
    await waitFor(() =>
      expect(screen.getByText("关闭占用进程并重试")).toBeEnabled(),
    );
  });
});

// ---------------------------------------------------------------------------
// task-052 G5：区分「真删了」与「本来就不存在」（走查缺陷——「已清理 1 项，释放 0 B」）
// ---------------------------------------------------------------------------
describe("已不存在 vs 已清理（G5）", () => {
  it("alreadyGoneCount > 0 时文案补「M 项已不存在（未计入释放量）」", async () => {
    mockInvoke({
      cleanup_execute: () =>
        Promise.resolve(
          ok({
            results: [
              {
                itemId: 1,
                path: "C:\\Temp\\locked.txt",
                deleted: true,
                alreadyGone: false,
                bytesFreed: 12,
                error: null,
                lockingProcesses: [],
              },
              {
                itemId: 2,
                path: "C:\\Temp\\vanished.txt",
                deleted: false,
                alreadyGone: true,
                bytesFreed: 0,
                error: null,
                lockingProcesses: [],
              },
            ],
            deletedCount: 1,
            failedCount: 0,
            alreadyGoneCount: 1,
            bytesFreedTotal: 12,
          }),
        ),
    });

    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();

    await waitFor(() =>
      expect(screen.getByText(/已清理 1 项，释放 12 B；1 项已不存在（未计入释放量）/)).toBeInTheDocument(),
    );
  });

  it("alreadyGoneCount == 0 时保持原文案（不出现「已不存在」）", async () => {
    mockInvoke({
      cleanup_execute: () =>
        Promise.resolve(
          ok({
            results: [
              {
                itemId: 1,
                path: "C:\\Temp\\locked.txt",
                deleted: true,
                alreadyGone: false,
                bytesFreed: 12,
                error: null,
                lockingProcesses: [],
              },
            ],
            deletedCount: 1,
            failedCount: 0,
            alreadyGoneCount: 0,
            bytesFreedTotal: 12,
          }),
        ),
    });

    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();

    await waitFor(() => expect(screen.getByText(/已清理 1 项，释放 12 B/)).toBeInTheDocument());
    expect(document.body.textContent ?? "").not.toContain("已不存在");
  });

  it("已不存在的条目不得渲染成失败明细", async () => {
    mockInvoke({
      cleanup_execute: () =>
        Promise.resolve(
          ok({
            results: [
              {
                itemId: 1,
                path: "C:\\Temp\\vanished.txt",
                deleted: false,
                alreadyGone: true,
                bytesFreed: 0,
                error: null,
                lockingProcesses: [],
              },
            ],
            deletedCount: 0,
            failedCount: 0,
            alreadyGoneCount: 1,
            bytesFreedTotal: 0,
          }),
        ),
    });

    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();

    await waitFor(() => expect(screen.getByText(/1 项已不存在/)).toBeInTheDocument());
    // 没有失败项 → 不应出现「未知原因」这种假失败行，也不该出现重试按钮。
    expect(document.body.textContent ?? "").not.toContain("未知原因");
    expect(screen.queryByText("关闭占用进程并重试")).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// task-052 G2：清理列表分页（走查缺陷——原硬编码 limit:100，第 101 条之后不可见）
// ---------------------------------------------------------------------------
describe("清理列表分页（G2）", () => {
  /** 造第 n 页的假数据：每页 size 递减，便于区分页。 */
  const makeRows = (page: number, count: number) =>
    Array.from({ length: count }, (_, i) => ({
      id: (page - 1) * 100 + i + 1,
      path: `C:\\Temp\\p${page}_${i}.tmp`,
      sizeBytes: 1000 - i,
      moduleCode: "A",
      sessionId: 1,
      riskLevel: "L1",
    }));

  it("首屏按 {page:1, pageSize:100} 请求，并展示总数与页码", async () => {
    await renderLoaded();

    const call = mockedInvoke.mock.calls.find(([cmd]) => cmd === "cleanup_list_pending");
    expect(call?.[1]).toEqual({ page: 1, pageSize: 100 });

    expect(screen.getByText(/第 1 \/ 1 页（共 1 条）/)).toBeInTheDocument();
  });

  it("总数 > pageSize 时出现两页，下一页请求 page=2 且清空已选", async () => {
    // 150 条：第 1 页 100 条、第 2 页 50 条。
    mockInvoke({
      cleanup_list_pending: () => {
        // 第几次调用就是第几页（首屏 1 次 + 翻页 1 次）。
        const n = mockedInvoke.mock.calls.filter(
          ([cmd]) => cmd === "cleanup_list_pending",
        ).length;
        return Promise.resolve(
          n === 1
            ? pageOf(makeRows(1, 100), 150, 1, 100)
            : pageOf(makeRows(2, 50), 150, 2, 100),
        );
      },
    });

    render(<Items />);
    await waitFor(() => expect(screen.getByText(/第 1 \/ 2 页（共 150 条）/)).toBeInTheDocument());

    // 第 1 页勾选 1 项。
    selectFirstRow();
    expect(screen.getByText(/已选 1 项/)).toBeInTheDocument();

    // 上一页在第 1 页必须禁用。
    expect(screen.getByText("上一页")).toBeDisabled();

    fireEvent.click(screen.getByText("下一页"));

    await waitFor(() => expect(screen.getByText(/第 2 \/ 2 页（共 150 条）/)).toBeInTheDocument());

    // 翻页清空勾选：否则会跨页误删用户看不见的条目。
    expect(screen.getByText(/已选 0 项/)).toBeInTheDocument();

    // 第 2 页确实换了数据。
    await waitFor(() => expect(screen.getByText(/p2_0\.tmp/)).toBeInTheDocument());

    // 第 2 页时下一页必须禁用（page*pageSize >= total）。
    expect(screen.getByText("下一页")).toBeDisabled();
  });

  it("翻页请求带上真实页码（不读闭包旧 state）", async () => {
    mockInvoke({
      cleanup_list_pending: () => {
        const n = mockedInvoke.mock.calls.filter(
          ([cmd]) => cmd === "cleanup_list_pending",
        ).length;
        return Promise.resolve(
          n === 1 ? pageOf(makeRows(1, 100), 150, 1, 100) : pageOf(makeRows(2, 50), 150, 2, 100),
        );
      },
    });

    render(<Items />);
    await waitFor(() => expect(screen.getByText(/第 1 \/ 2 页/)).toBeInTheDocument());

    fireEvent.click(screen.getByText("下一页"));
    await waitFor(() => expect(screen.getByText(/第 2 \/ 2 页/)).toBeInTheDocument());

    const calls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_list_pending");
    expect(calls[0][1]).toEqual({ page: 1, pageSize: 100 });
    expect(calls[1][1]).toEqual({ page: 2, pageSize: 100 });
  });
});

// task-057：confirm 文案根据 prefs.autoRestartOnClose 追加提示
describe("重试 confirm 文案联动（task-057）", () => {
  it("开关开启时：confirm 文案包含「自动重启被关闭」提示", async () => {
    mockInvoke({
      get_prefs: () => Promise.resolve(ok({ autoRestartOnClose: true })),
    });
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    const confirmMock = vi.mocked(window.confirm);
    confirmMock.mockClear();
    confirmMock.mockReturnValue(true);
    fireEvent.click(screen.getByText("关闭占用进程并重试"));
    const text = confirmMock.mock.calls[0][0] as string;
    expect(text).toContain("自动重启被关闭");
  });

  it("开关关闭时：confirm 文案不含重启提示（默认 fail-closed）", async () => {
    mockInvoke({
      get_prefs: () => Promise.resolve(ok({ autoRestartOnClose: false })),
    });
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    const confirmMock = vi.mocked(window.confirm);
    confirmMock.mockClear();
    confirmMock.mockReturnValue(true);
    fireEvent.click(screen.getByText("关闭占用进程并重试"));
    const text = confirmMock.mock.calls[0][0] as string;
    expect(text).not.toContain("自动重启被关闭");
  });
});

// task-060：关闭进程期间的进度反馈
describe("关闭进度反馈（task-060）", () => {
  it("retrying 期间按事件显示「已等 Xs」，超 30s 补「仍在等待」", async () => {
    // 捕获 Items 注册的事件回调，手动推送进度
    let emit: ((e: { payload: { elapsedSecs: number } }) => void) | null = null;
    mockedListen.mockImplementation((async (_evt: string, cb: never) => {
      emit = cb;
      return () => {};
    }) as never);

    // 让 cleanup_retry_locked 永不 resolve，把 UI 卡在 retrying=true
    mockInvoke({ cleanup_retry_locked: () => new Promise(() => {}) });
    vi.mocked(window.confirm).mockReturnValue(true);

    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());
    fireEvent.click(screen.getByText("关闭占用进程并重试"));

    // listen 是异步的，等回调注册上来
    await waitFor(() => expect(emit).not.toBeNull());

    // 1) 正常区间：显示已等秒数与上限
    act(() => emit!({ payload: { elapsedSecs: 7 } }));
    expect(
      await screen.findByText(/正在关闭进程… 已等 7s（最多 30s）/)
    ).toBeInTheDocument();

    // 2) 超过 30s：不报错、继续显示，只补一句「仍在等待系统响应」
    //    （RmShutdown 没有超时参数，我们中断不了它）
    act(() => emit!({ payload: { elapsedSecs: 31 } }));
    expect(
      await screen.findByText(/已等 31s（最多 30s），已超过预期，仍在等待系统响应/)
    ).toBeInTheDocument();
  });
});

// task-064：风险徽标 + 全选 L1
describe("风险徽标与全选 L1（task-064）", () => {
  const MIXED = [
    { id: 1, path: "C://a.tmp", sizeBytes: 100, moduleCode: "A", sessionId: 1, riskLevel: "L1" },
    { id: 2, path: "C://b.tmp", sizeBytes: 200, moduleCode: "A", sessionId: 1, riskLevel: "L1" },
    { id: 3, path: "C://c.log", sizeBytes: 300, moduleCode: "A", sessionId: 1, riskLevel: "L2" },
    { id: 4, path: "C://d.sys", sizeBytes: 400, moduleCode: "A", sessionId: 1, riskLevel: "L3" },
  ];

  it("每行渲染 L1/L2/L3 徽标，说明挂在 title（原生 tooltip）上", async () => {
    mockInvoke({ cleanup_list_pending: () => Promise.resolve(pageOf(MIXED, 4)) });

    render(<Items />);
    await waitFor(() => expect(screen.getByText("a.tmp", { exact: false })).toBeInTheDocument());

    // 两条 L1、各一条 L2/L3
    expect(screen.getAllByText("L1").length).toBe(2);
    expect(screen.getByText("L2")).toBeInTheDocument();
    expect(screen.getByText("L3")).toBeInTheDocument();

    // hover 说明（title 属性）
    expect(screen.getAllByText("L1")[0].getAttribute("title")).toContain("安全缓存");
    expect(screen.getByText("L2").getAttribute("title")).toContain("需确认");
    expect(screen.getByText("L3").getAttribute("title")).toContain("禁止自动清理");
  });

  it("点「全选 L1」只勾 L1，L2/L3 保持不勾", async () => {
    mockInvoke({ cleanup_list_pending: () => Promise.resolve(pageOf(MIXED, 4)) });

    render(<Items />);
    await waitFor(() => expect(screen.getByText("a.tmp", { exact: false })).toBeInTheDocument());

    fireEvent.click(screen.getByText("全选 L1（安全）"));

    const boxes = Array.from(
      document.querySelectorAll("tbody input[type=checkbox]"),
    ) as HTMLInputElement[];
    // issue #53：L3 行不再渲染 checkbox，只剩 2 个 L1 + 1 个 L2。
    expect(boxes.length).toBe(3);
    // 前两行是 L1 → 勾上；第三行 L2 → 不勾
    expect(boxes[0].checked).toBe(true);
    expect(boxes[1].checked).toBe(true);
    expect(boxes[2].checked).toBe(false);
    // L3 行没有勾选框，也就没有任何全选路径能把它带进 selected。
    const l3Row = screen.getByText("d.sys", { exact: false }).closest("tr") as HTMLElement;
    expect(l3Row.querySelector("input[type=checkbox]")).toBeNull();

    // 已选统计：2 项，100 + 200 = 300 B
    expect(screen.getByText(/已选 2 项，共 300 B/)).toBeInTheDocument();
  });

  it("本页没有 L1 时按钮禁用（不能误以为能一键清空）", async () => {
    const onlyL2 = [MIXED[2], MIXED[3]];
    mockInvoke({ cleanup_list_pending: () => Promise.resolve(pageOf(onlyL2, 2)) });

    render(<Items />);
    await waitFor(() => expect(screen.getByText("c.log", { exact: false })).toBeInTheDocument());

    const btn = screen.getByText("全选 L1（安全）").closest("button") as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
  });
});

// ===================== task-077：盘筛选 =====================

describe("盘筛选（task-077）", () => {
  const DRIVES = [
    { letter: "C", totalBytes: 100, freeBytes: 40 },
    { letter: "D", totalBytes: 200, freeBytes: 20 },
  ];

  it("枚举到固定盘时显示下拉框，选项含「全部」与各盘符", async () => {
    mockInvoke({ drive_list: () => Promise.resolve(ok(DRIVES)) });
    render(<Items />);

    const sel = await screen.findByLabelText("按磁盘筛选");
    expect(sel).toBeTruthy();
    // 「全部」+ C: + D: 三个选项
    expect(screen.getByText("全部")).toBeTruthy();
    expect(screen.getByText("C:")).toBeTruthy();
    expect(screen.getByText("D:")).toBeTruthy();
  });

  it("切换盘后以 drive 入参重拉第 1 页", async () => {
    mockInvoke({ drive_list: () => Promise.resolve(ok(DRIVES)) });
    render(<Items />);

    const sel = await screen.findByLabelText("按磁盘筛选");
    fireEvent.change(sel, { target: { value: "D" } });

    await waitFor(() => {
      const calls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_list_pending");
      // 首次挂载不带 drive（不筛选），切换后带 drive: "D"
      expect(calls[0][1]).toEqual({ page: 1, pageSize: 100 });
      expect(calls[calls.length - 1][1]).toEqual({ page: 1, pageSize: 100, drive: "D" });
    });
  });

  it("切换盘时清空已勾选（否则「清理已选」会删掉看不见的项）", async () => {
    mockInvoke({ drive_list: () => Promise.resolve(ok(DRIVES)) });
    render(<Items />);

    // 勾一条
    await waitFor(() => expect(screen.getByText(/locked\.txt/)).toBeInTheDocument());
    selectFirstRow();
    await waitFor(() => expect(screen.getByText(/已选 1 项/)).toBeInTheDocument());

    // 切盘 → 勾选清零
    fireEvent.change(screen.getByLabelText("按磁盘筛选"), { target: { value: "D" } });
    await waitFor(() => expect(screen.getByText(/已选 0 项/)).toBeInTheDocument());
  });

  it("枚举不到盘时不显示下拉框（不给空下拉框）", async () => {
    mockInvoke({ drive_list: () => Promise.resolve(ok(null)) });
    render(<Items />);

    // 等列表渲染完
    await waitFor(() => expect(screen.getByText(/第 1 \//)).toBeInTheDocument());
    expect(screen.queryByLabelText("按磁盘筛选")).toBeNull();
  });

  it("枚举失败也不影响列表（降级为无筛选器）", async () => {
    mockInvoke({ drive_list: () => Promise.reject("enum failed") });
    render(<Items />);

    await waitFor(() => expect(screen.getByText(/第 1 \//)).toBeInTheDocument());
    expect(screen.queryByLabelText("按磁盘筛选")).toBeNull();
    // 列表本身照常显示
    expect(screen.getAllByRole("checkbox").length).toBeGreaterThan(0);
  });
});

// ===== task-082：路径列横向滚动 =====
//
// 路径常常长到几百字符（浏览器缓存的 hash 目录尤其夸张），折行会把每行撑成
// 三五行、整张表失去可读性。改成「一行 + 横向滚动 + hover 看完整」。

describe("路径列横向滚动（task-082）", () => {
  it("路径列包了一层可横向滚动的容器（overflow-x 写在 td 上不生效）", async () => {
    mockInvoke();
    render(<Items />);
    await waitFor(() => expect(screen.getByText("C:\\Temp\\locked.txt")).toBeInTheDocument());

    const cell = screen.getByText("C:\\Temp\\locked.txt");
    const box = cell.tagName === "DIV" ? cell : cell.querySelector("div");
    expect(box).toBeTruthy();
    expect(box!.style.maxWidth).toBe("400px");
    expect(box!.style.overflowX).toBe("auto");
    expect(box!.style.whiteSpace).toBe("nowrap");
  });

  it("hover 显示完整路径（title 挂在 td 上）", async () => {
    mockInvoke();
    render(<Items />);
    await waitFor(() => expect(screen.getByText("C:\\Temp\\locked.txt")).toBeInTheDocument());

    const td = screen.getByText("C:\\Temp\\locked.txt").closest("td");
    expect(td?.getAttribute("title")).toBe("C:\\Temp\\locked.txt");
  });
});

// ===== task-083：软件列 + 折叠分组 =====
//
// 软件缓存条目（moduleCode === "software_cache"）按 category slug 反推成可读的
// 软件名；其余条目显示「—」。同软件的多个待清理项在 UI 上合成一组，可折叠。

describe("软件列与折叠分组（task-083）", () => {
  const SW = [
    {
      id: 1,
      path: "C:\\Users\\me\\AppData\\Code\\Cache\\a",
      sizeBytes: 100,
      moduleCode: "software_cache",
      sessionId: 1,
      riskLevel: "L1",
      category: "software_cache_visual_studio_code",
      impactNote: "删了会怎样：下次启动 VSCode 自动重建",
      rebuildNote: "重建方式：打开 VSCode 即恢复",
    },
    {
      id: 2,
      path: "C:\\Users\\me\\AppData\\Code\\Cache\\b",
      sizeBytes: 200,
      moduleCode: "software_cache",
      sessionId: 1,
      riskLevel: "L1",
      category: "software_cache_visual_studio_code",
    },
    {
      id: 3,
      path: "C:\\Temp\\x.tmp",
      sizeBytes: 300,
      moduleCode: "temp",
      sessionId: 1,
      riskLevel: "L2",
    },
  ];

  it("软件缓存条目显示软件名，其余显示「—」", async () => {
    mockInvoke({ cleanup_list_pending: () => Promise.resolve(pageOf(SW, 3)) });
    render(<Items />);
    await waitFor(() => expect(screen.getByText(/Cache\\a/)).toBeInTheDocument());

    // slug `visual_studio_code` → "Visual Studio Code"，每条 VSCode 行各一个单元格
    expect(screen.getAllByText("Visual Studio Code").length).toBe(2);

    // 非软件条目（temp 模块）的软件列显示「—」。
    const tempRow = screen.getByText(/x\.tmp/).closest("tr")!;
    const softwareCell = tempRow.querySelectorAll("td")[2];
    expect(softwareCell.textContent).toBe("—");
  });

  it("同软件多项合成一组，组头显示数量并可折叠", async () => {
    mockInvoke({ cleanup_list_pending: () => Promise.resolve(pageOf(SW, 3)) });
    render(<Items />);
    await waitFor(() => expect(screen.getByText(/Cache\\a/)).toBeInTheDocument());

    // 组头：Visual Studio Code（2 项）
    const header = screen.getByText(/Visual Studio Code（2 项）/);
    expect(header).toBeInTheDocument();

    // 初始展开：两条 VSCode 路径都在
    expect(screen.getByText(/Cache\\a/)).toBeInTheDocument();
    expect(screen.getByText(/Cache\\b/)).toBeInTheDocument();

    // 点组头折叠 → 第二条隐藏，首行仍在
    fireEvent.click(header);
    await waitFor(() => expect(screen.queryByText(/Cache\\b/)).toBeNull());
    expect(screen.getByText(/Cache\\a/)).toBeInTheDocument();

    // 再次点展开 → 第二条回来
    fireEvent.click(screen.getByText(/Visual Studio Code（2 项）/));
    await waitFor(() => expect(screen.getByText(/Cache\\b/)).toBeInTheDocument());
  });

  it("hover 优先用规则库逐项说明（impact + rebuild note）", async () => {
    mockInvoke({ cleanup_list_pending: () => Promise.resolve(pageOf(SW, 3)) });
    render(<Items />);
    await waitFor(() => expect(screen.getByText(/Cache\\a/)).toBeInTheDocument());

    const badge = screen.getAllByText("L1")[0];
    const title = badge.getAttribute("title") ?? "";
    expect(title).toContain("删了会怎样");
    expect(title).toContain("重建方式");
  });
});

// ===== issue #53：DryRun 预演门禁、清理确认、L2 二次确认与 L3/L0 语义 =====

describe("issue #53 清理强制预演与风险门禁", () => {
  const RISK_ROWS = [
    {
      id: 11,
      path: "C:\\Temp\\l0.tmp",
      sizeBytes: 10,
      moduleCode: "temp",
      sessionId: 1,
      riskLevel: "L0",
    },
    {
      id: 12,
      path: "C:\\Temp\\l1.tmp",
      sizeBytes: 20,
      moduleCode: "temp",
      sessionId: 1,
      riskLevel: "L1",
    },
    {
      id: 13,
      path: "C:\\Temp\\l2.tmp",
      sizeBytes: 30,
      moduleCode: "browser",
      sessionId: 1,
      riskLevel: "L2",
      impactNote: "可能丢失浏览器登录态",
      rebuildNote: "重新登录即可恢复",
    },
    {
      id: 14,
      path: "C:\\Windows\\System32\\l3.sys",
      sizeBytes: 40,
      moduleCode: "system",
      sessionId: 1,
      riskLevel: "L3",
    },
  ];

  /** 按路径定位行内 checkbox（只有 L1/L2 行存在）。 */
  const rowCheckbox = (path: string) =>
    screen.getByLabelText(`选择 ${path}`) as HTMLInputElement;

  const renderRiskRows = async (overrides: Record<string, () => Promise<unknown>> = {}) => {
    mockInvoke({
      cleanup_list_pending: () => Promise.resolve(pageOf(RISK_ROWS, RISK_ROWS.length)),
      ...overrides,
    });
    render(<Items />);
    await waitFor(() => expect(document.querySelector("tbody tr")).toBeTruthy());
  };

  it("未预演点击「清理已选」会先自动 DryRun，并携带 token 调用 cleanup_execute", async () => {
    await renderRiskRows();
    fireEvent.click(rowCheckbox("C:\\Temp\\l1.tmp"));
    clickCleanupConfirming();

    await waitFor(() =>
      expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(true),
    );

    const dryIndex = mockedInvoke.mock.calls.findIndex(([cmd]) => cmd === "cleanup_dry_run");
    const execIndex = mockedInvoke.mock.calls.findIndex(([cmd]) => cmd === "cleanup_execute");
    expect(dryIndex).toBeGreaterThanOrEqual(0);
    expect(execIndex).toBeGreaterThan(dryIndex);
    expect(mockedInvoke.mock.calls[dryIndex][1]).toEqual({ itemIds: [12] });
    expect(mockedInvoke.mock.calls[execIndex][1]).toEqual({
      itemIds: [12],
      dryRunToken: "tok-default",
    });
  });

  it("已有有效预演时复用，不重复调用 cleanup_dry_run", async () => {
    await renderRiskRows();
    fireEvent.click(rowCheckbox("C:\\Temp\\l1.tmp"));
    fireEvent.click(screen.getByText("预览可清理项"));
    await waitFor(() => expect(screen.getByText(/涉及 1 个模块/)).toBeInTheDocument());

    mockedInvoke.mockClear();
    clickCleanupConfirming();

    await waitFor(() =>
      expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(true),
    );
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_dry_run")).toBe(false);
    const execCall = mockedInvoke.mock.calls.find(([cmd]) => cmd === "cleanup_execute");
    expect(execCall?.[1]).toEqual({ itemIds: [12], dryRunToken: "tok-default" });
  });

  it("选择变化后旧预演失效，清理前会重新 DryRun 并换用新凭证", async () => {
    let dryCount = 0;
    await renderRiskRows({
      cleanup_list_pending: () => Promise.resolve(pageOf(RISK_ROWS.slice(1, 3), 2)),
      cleanup_dry_run: () => {
        dryCount += 1;
        return Promise.resolve(
          ok({
            totalItems: dryCount === 1 ? 1 : 2,
            totalBytes: dryCount === 1 ? 20 : 50,
            breakdown: [{ moduleCode: "temp", category: "test", bytes: 50 }],
            blockedByL3: [],
            dryRunToken: `tok-${dryCount}`,
          }),
        );
      },
    });
    fireEvent.click(rowCheckbox("C:\\Temp\\l1.tmp"));
    fireEvent.click(screen.getByText("预览可清理项"));
    await waitFor(() => expect(screen.getByText(/涉及 1 个模块/)).toBeInTheDocument());

    // 追加勾选 L2（放行 L2 二次确认），旧预演必须立即失效。
    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(rowCheckbox("C:\\Temp\\l2.tmp"));
    expect(screen.queryByText(/涉及 1 个模块/)).toBeNull();

    clickCleanupConfirming();
    await waitFor(() =>
      expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(true),
    );
    const dryCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_dry_run");
    expect(dryCalls.length).toBe(2);
    expect(dryCalls[1][1]).toEqual({ itemIds: [12, 13] });
    const execCall = mockedInvoke.mock.calls.find(([cmd]) => cmd === "cleanup_execute");
    expect(execCall?.[1]).toEqual({ itemIds: [12, 13], dryRunToken: "tok-2" });
  });

  it("DryRun 被 2002 红线阻断时绝不调用 cleanup_execute", async () => {
    await renderRiskRows({
      cleanup_list_pending: () => Promise.resolve(pageOf([RISK_ROWS[1]], 1)),
      cleanup_dry_run: () =>
        Promise.resolve({
          code: 2002,
          message: "命中红线",
          data: {
            blockedByL3: [
              { itemId: 12, path: "C:\\Temp\\l1.tmp", denialReason: "system_dir" },
            ],
          },
        }),
    });
    fireEvent.click(rowCheckbox("C:\\Temp\\l1.tmp"));
    clickCleanupConfirming();

    await waitFor(() =>
      expect(screen.getByText(/1 项命中红线，已阻止清理/)).toBeInTheDocument(),
    );
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(false);
  });

  it("DryRun 成功但缺少凭证时 fail-closed，不调用 cleanup_execute", async () => {
    await renderRiskRows({
      cleanup_list_pending: () => Promise.resolve(pageOf([RISK_ROWS[1]], 1)),
      cleanup_dry_run: () =>
        Promise.resolve(
          ok({ totalItems: 1, totalBytes: 20, breakdown: [], blockedByL3: [] }),
        ),
    });
    fireEvent.click(rowCheckbox("C:\\Temp\\l1.tmp"));
    clickCleanupConfirming();

    await waitFor(() =>
      expect(screen.getByText(/预演成功但未返回有效凭证/)).toBeInTheDocument(),
    );
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(false);
  });

  it("清理确认文案包含文件总数、预计释放字节、涉及模块数与 L2 影响", async () => {
    await renderRiskRows({
      cleanup_list_pending: () =>
        Promise.resolve(pageOf([RISK_ROWS[1], RISK_ROWS[2]], 2)),
      cleanup_dry_run: () =>
        Promise.resolve(
          ok({
            totalItems: 2,
            totalBytes: 12345,
            breakdown: [
              { moduleCode: "temp", category: "a", bytes: 10000 },
              { moduleCode: "browser", category: "b", bytes: 2345 },
            ],
            blockedByL3: [],
            dryRunToken: "tok-confirm",
          }),
        ),
    });
    fireEvent.click(rowCheckbox("C:\\Temp\\l1.tmp"));
    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(rowCheckbox("C:\\Temp\\l2.tmp"));

    const confirmMock = vi.mocked(window.confirm);
    confirmMock.mockClear();
    clickCleanupConfirming();
    await waitFor(() =>
      expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(true),
    );

    const text = confirmMock.mock.calls[confirmMock.mock.calls.length - 1][0] as string;
    expect(text).toContain("待清理文件总数：2 项");
    expect(text).toContain("预计释放空间：");
    expect(text).toContain("12345 字节");
    expect(text).toContain("涉及模块数：2 个");
    expect(text).toContain("L2 影响：含 1 项 L2 风险项");
    expect(text).toContain("C:\\Temp\\l2.tmp");
    expect(text).toContain("可能丢失浏览器登录态");
    expect(text).toContain("重新登录即可恢复");
  });

  it("勾选 L2 弹二次确认：取消保持未选，确认后才勾选", async () => {
    await renderRiskRows({
      cleanup_list_pending: () => Promise.resolve(pageOf([RISK_ROWS[2]], 1)),
    });
    const cb = rowCheckbox("C:\\Temp\\l2.tmp");

    vi.mocked(window.confirm).mockReturnValue(false);
    fireEvent.click(cb);
    expect(cb.checked).toBe(false);
    expect(screen.getByText(/已选 0 项/)).toBeInTheDocument();
    const text = vi.mocked(window.confirm).mock.calls[0][0] as string;
    expect(text).toContain("L2 风险项二次确认");
    expect(text).toContain("C:\\Temp\\l2.tmp");
    expect(text).toContain("可能丢失浏览器登录态");
    expect(text).toContain("重新登录即可恢复");
    expect(text).toContain("保险箱");

    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(cb);
    expect(cb.checked).toBe(true);
    expect(screen.getByText(/已选 1 项/)).toBeInTheDocument();
  });

  it("表头全选只覆盖 L1/L2，不含 L3/L0；包含 L2 时先二次确认", async () => {
    await renderRiskRows();
    const l0Row = screen.getByText("C:\\Temp\\l0.tmp").closest("tr")!;
    const l3Row = screen.getByText("C:\\Windows\\System32\\l3.sys").closest("tr")!;
    expect(l0Row.querySelector("input[type=checkbox]")).toBeNull();
    expect(l3Row.querySelector("input[type=checkbox]")).toBeNull();
    expect(l3Row.querySelector("span[title]")?.getAttribute("title")).toContain("L3 禁止删除");
    expect(l0Row.querySelector("span[title]")?.getAttribute("title")).toContain("L0");

    const header = screen.getByLabelText("全选可清理项") as HTMLInputElement;
    vi.mocked(window.confirm).mockReturnValue(false);
    fireEvent.click(header);
    expect(screen.getByText(/已选 0 项/)).toBeInTheDocument();
    const cancelText = vi.mocked(window.confirm).mock.calls[0][0] as string;
    expect(cancelText).toContain("全选可清理项将包含本页 1 项 L2 风险项");
    expect(cancelText).toContain("C:\\Temp\\l2.tmp");

    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(header);
    await waitFor(() => expect(screen.getByText(/已选 2 项/)).toBeInTheDocument());
    expect(rowCheckbox("C:\\Temp\\l1.tmp").checked).toBe(true);
    expect(rowCheckbox("C:\\Temp\\l2.tmp").checked).toBe(true);
    expect(document.querySelectorAll("tbody input[type=checkbox]").length).toBe(2);
  });

  it("移除「一键清理 L0」入口，L0/L3 均无勾选路径", async () => {
    await renderRiskRows();
    expect(screen.queryByText(/一键清理 L0/)).toBeNull();
    expect(document.querySelectorAll("tbody input[type=checkbox]").length).toBe(2);
  });

  it("还原点失败（2007）确认继续时，用同一凭证带 skipRestorePoint 重试", async () => {
    let execCount = 0;
    await renderRiskRows({
      cleanup_list_pending: () => Promise.resolve(pageOf([RISK_ROWS[1]], 1)),
      cleanup_execute: () => {
        execCount += 1;
        if (execCount === 1) {
          return Promise.resolve({ code: 2007, message: "restore point failed", data: null });
        }
        return Promise.resolve(
          ok({ results: [], deletedCount: 0, failedCount: 0, bytesFreedTotal: 0 }),
        );
      },
    });
    fireEvent.click(rowCheckbox("C:\\Temp\\l1.tmp"));
    clickCleanupConfirming();

    await waitFor(() =>
      expect(
        mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_execute").length,
      ).toBe(2),
    );
    const execCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_execute");
    expect(execCalls[0][1]).toEqual({ itemIds: [12], dryRunToken: "tok-default" });
    expect(execCalls[1][1]).toEqual({
      itemIds: [12],
      dryRunToken: "tok-default",
      skipRestorePoint: true,
    });
    const confirmTexts = vi.mocked(window.confirm).mock.calls.map(([t]) => String(t));
    expect(confirmTexts.some((t) => t.includes("系统还原点创建失败"))).toBe(true);
  });
});

describe("issue #58：还原点结果展示与降级确认", () => {
  const SUMMARY_NO_RESTORE = {
    results: [],
    deletedCount: 0,
    failedCount: 0,
    bytesFreedTotal: 0,
  };

  const SUMMARY_WITH_RESTORE = {
    ...SUMMARY_NO_RESTORE,
    restorePointName: "C-clean cleanup #0 2026-12-25 00:00:00",
    restorePointSeq: 42,
  };

  it("清理成功时展示还原点名称与序号", async () => {
    mockInvoke({ cleanup_execute: () => Promise.resolve(ok(SUMMARY_WITH_RESTORE)) });
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();

    await waitFor(() =>
      expect(screen.getByText(/清理前已创建系统还原点/)).toBeInTheDocument(),
    );
    const body = document.body.textContent ?? "";
    expect(body).toContain("C-clean cleanup #0 2026-12-25 00:00:00");
    expect(body).toContain("（#42）");
  });

  it("还原点失败（2007）取消后不重试并提示已取消", async () => {
    mockInvoke({
      cleanup_execute: () =>
        Promise.resolve({ code: 2007, message: "restore point failed", data: null }),
    });
    await renderLoaded();
    selectFirstRow();
    const confirmMock = vi.mocked(window.confirm);
    confirmMock.mockReset();
    confirmMock.mockReturnValueOnce(true);
    confirmMock.mockReturnValueOnce(false);
    fireEvent.click(screen.getByText("清理已选"));

    await waitFor(() =>
      expect(screen.getByText(/已取消清理：系统还原点创建失败/)).toBeInTheDocument(),
    );
    expect(mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_execute")).toHaveLength(1);
  });

  it("还原点失败（2007）确认继续时如实标注本次未创建", async () => {
    let execCount = 0;
    mockInvoke({
      cleanup_execute: () => {
        execCount += 1;
        if (execCount === 1) {
          return Promise.resolve({ code: 2007, message: "restore point failed", data: null });
        }
        return Promise.resolve(ok(SUMMARY_NO_RESTORE));
      },
    });
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();

    await waitFor(() =>
      expect(screen.getByText(/本次未创建系统还原点（已按您的确认继续清理）/)).toBeInTheDocument(),
    );
  });

  it("重试时还原点失败（2007）确认继续后带 skipRestorePoint 并标注未创建", async () => {
    await renderLoaded();
    selectFirstRow();
    clickCleanupConfirming();
    await waitFor(() => expect(screen.getByText("关闭占用进程并重试")).toBeInTheDocument());

    let retryCount = 0;
    mockInvoke({
      cleanup_retry_locked: () => {
        retryCount += 1;
        if (retryCount === 1) {
          return Promise.resolve({ code: 2007, message: "restore point failed", data: null });
        }
        return Promise.resolve(ok(RETRY_RESP));
      },
    });
    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(screen.getByText("关闭占用进程并重试"));

    await waitFor(() =>
      expect(screen.getByText("已关闭 1 个进程，重试成功 1 项")).toBeInTheDocument(),
    );
    const retryCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_retry_locked");
    expect(retryCalls).toHaveLength(2);
    expect(retryCalls[0][1]).toEqual({ itemIds: [1] });
    expect(retryCalls[1][1]).toEqual({ itemIds: [1], skipRestorePoint: true });
    expect(screen.getByText(/本次未创建系统还原点（已按您的确认继续清理）/)).toBeInTheDocument();
  });
});

// ===================== issue #55：一键全量扫描结果展示 =====================

const FULL_SCAN_SUMMARY: FullScanResult = {
  sessionId: 55,
  status: "finished",
  summary: {
    totalItems: 12,
    totalBytes: 2048,
    cancelled: false,
    supplemental: {
      residual: { registryItems: [1], fileItems: [1, 2], totalBytes: 100 },
      bigFiles: {
        categories: [],
        topFiles: [1, 2, 3],
        targetSpaces: [],
        totalBytes: 100,
        truncated: false,
      },
      registryHealth: {
        runItems: [1],
        uninstallItems: [],
        taskItems: [1, 2],
        taskScanAvailable: true,
      },
      winsxsManual: true,
    },
  },
  error: null,
};

describe("一键全量扫描结果摘要（issue #55）", () => {
  it("完成态展示已入库清理项、只读维度摘要与 WinSxS 手动入口", async () => {
    render(<Items fullScanResult={FULL_SCAN_SUMMARY} />);

    const banner = await screen.findByTestId("full-scan-results");
    expect(banner.textContent).toContain("一键全量扫描结果 · 会话 #55");
    expect(banner.textContent).toContain("已入库清理项（应用缓存 / 系统临时与日志等）：12 项");
    expect(banner.textContent).toContain("1 条注册表残留、2 条文件残留");
    expect(banner.textContent).toContain("3 条地图结果");
    expect(banner.textContent).toContain("注册表健康：3 条");
    expect(banner.textContent).toContain(
      "WinSxS 组件存储：需在仪表盘「Windows 组件存储」卡片手动分析",
    );
  });

  it("取消态明确标注已保留结果，未扫描的维度不伪装成 0 条", async () => {
    const cancelled: FullScanResult = {
      ...FULL_SCAN_SUMMARY,
      status: "cancelled",
      summary: {
        ...FULL_SCAN_SUMMARY.summary!,
        cancelled: true,
        supplemental: { winsxsManual: true },
      },
    };
    render(<Items fullScanResult={cancelled} />);

    const banner = await screen.findByTestId("full-scan-results");
    expect(banner.textContent).toContain("扫描已取消，已扫描结果已保留");
    expect(banner.textContent).toContain("已入库清理项（应用缓存 / 系统临时与日志等）：12 项");
    expect(banner.textContent?.match(/未扫描（已取消或超出预算）/g)).toHaveLength(3);
  });
});

// ===== issue #59：扫描占用标记 + 清理前预检三选一 =====

describe("issue #59：扫描占用标记与清理前预检", () => {
  const NOTEPAD = { pid: 5678, appName: "notepad.exe", serviceName: null };
  const EXPLORER = { pid: 4321, appName: "explorer.exe", serviceName: null };

  const OCCUPIED_ROW = {
    id: 121,
    path: "C:\\Temp\\busy.log",
    sizeBytes: 512,
    moduleCode: "temp",
    sessionId: 1,
    riskLevel: "L1",
    category: "temp_log",
    impactNote: null,
    rebuildNote: null,
    occupiedBy: [NOTEPAD],
  };

  const FREE_ROW = {
    id: 122,
    path: "C:\\Temp\\free.log",
    sizeBytes: 256,
    moduleCode: "temp",
    sessionId: 1,
    riskLevel: "L1",
    category: "temp_log",
    impactNote: null,
    rebuildNote: null,
  };

  const preflightOneOccupied = () =>
    ok({
      totalItems: 2,
      occupiedItems: [
        { itemId: 121, path: OCCUPIED_ROW.path, processes: [NOTEPAD], refused: [] },
      ],
      occupiedItemIds: [121],
      remainingItemIds: [122],
      allOccupied: false,
      refusedProcesses: [],
    });

  const rowBox = (path: string) =>
    screen.getByLabelText(`选择 ${path}`) as HTMLInputElement;

  const renderTwoRows = async (overrides: Record<string, () => Promise<unknown>> = {}) => {
    mockInvoke({
      cleanup_list_pending: () => Promise.resolve(pageOf([OCCUPIED_ROW, FREE_ROW], 2)),
      cleanup_preflight: () => Promise.resolve(preflightOneOccupied()),
      ...overrides,
    });
    render(<Items />);
    await waitFor(() => expect(screen.getByText(/busy\.log/)).toBeInTheDocument());
  };

  it("表格对扫描阶段标记的占用项展示「占用中」与占用进程", async () => {
    await renderTwoRows();
    expect(screen.getByText("占用中")).toBeInTheDocument();
    const occupiedRow = screen.getByText(/busy\.log/).closest("tr")!;
    expect(occupiedRow.textContent).toContain("notepad.exe (PID 5678)");
    expect(occupiedRow.textContent).toContain("占用中");
    const freeRow = screen.getByText(/free\.log/).closest("tr")!;
    expect(freeRow.textContent).toContain("—");
    expect(freeRow.textContent).not.toContain("占用中");
  });

  it("清理前预检列出被占用项、占用进程与三个选项；取消不关闭不删除", async () => {
    await renderTwoRows();
    fireEvent.click(rowBox(OCCUPIED_ROW.path));
    fireEvent.click(screen.getByText("清理已选"));

    const panel = await screen.findByTestId("cleanup-preflight");
    expect(panel.textContent).toContain("清理前预检：1 项被占用（共 2 项）");
    expect(panel.textContent).toContain(OCCUPIED_ROW.path);
    expect(panel.textContent).toContain("notepad.exe (PID 5678)");
    expect(within(panel).getByText("关闭占用进程并继续")).toBeInTheDocument();
    expect(within(panel).getByText(/跳过被占用项/)).toBeInTheDocument();
    expect(within(panel).getByText("取消")).toBeInTheDocument();

    fireEvent.click(within(panel).getByText("取消"));
    await waitFor(() => expect(screen.queryByTestId("cleanup-preflight")).toBeNull());
    expect(
      mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_close_locking_processes"),
    ).toBe(false);
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_dry_run")).toBe(false);
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(false);
  });

  it("跳过被占用项只清理剩余子集，并强制重新 DryRun 绑定新 token", async () => {
    let dryCount = 0;
    await renderTwoRows({
      cleanup_dry_run: () => {
        dryCount += 1;
        return Promise.resolve(
          ok({
            totalItems: dryCount === 1 ? 2 : 1,
            totalBytes: dryCount === 1 ? 768 : 256,
            breakdown: [{ moduleCode: "temp", category: "temp_log", bytes: 256 }],
            blockedByL3: [],
            dryRunToken: dryCount === 1 ? "tok-all" : "tok-remaining",
          }),
        );
      },
      cleanup_execute: () =>
        Promise.resolve(
          ok({
            results: [
              {
                itemId: 122,
                path: FREE_ROW.path,
                deleted: true,
                alreadyGone: false,
                bytesFreed: 256,
                error: null,
                lockingProcesses: [],
              },
            ],
            deletedCount: 1,
            failedCount: 0,
            alreadyGoneCount: 0,
            bytesFreedTotal: 256,
          }),
        ),
    });
    fireEvent.click(rowBox(OCCUPIED_ROW.path));
    fireEvent.click(rowBox(FREE_ROW.path));
    // 先手动预演缓存旧集合凭证 tok-all；跳过占用项后不得复用旧 token。
    fireEvent.click(screen.getByText("预览可清理项"));
    await waitFor(() => expect(screen.getByText(/涉及 1 个模块/)).toBeInTheDocument());

    clickCleanupConfirming();
    const panel = await screen.findByTestId("cleanup-preflight");
    fireEvent.click(within(panel).getByText(/跳过被占用项/));
    await waitFor(() =>
      expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(true),
    );
    const dryCalls = mockedInvoke.mock.calls.filter(([cmd]) => cmd === "cleanup_dry_run");
    expect(dryCalls).toHaveLength(2);
    expect(dryCalls[1][1]).toEqual({ itemIds: [122] });
    const execCall = mockedInvoke.mock.calls.find(([cmd]) => cmd === "cleanup_execute");
    expect(execCall?.[1]).toEqual({ itemIds: [122], dryRunToken: "tok-remaining" });
    expect(
      mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_close_locking_processes"),
    ).toBe(false);
  });

  it("全部被占用时选择跳过会明确提示并停止，不调用 DryRun/执行", async () => {
    await renderTwoRows({
      cleanup_preflight: () =>
        Promise.resolve(
          ok({
            totalItems: 2,
            occupiedItems: [
              { itemId: 121, path: OCCUPIED_ROW.path, processes: [NOTEPAD], refused: [] },
              { itemId: 122, path: FREE_ROW.path, processes: [NOTEPAD], refused: [] },
            ],
            occupiedItemIds: [121, 122],
            remainingItemIds: [],
            allOccupied: true,
            refusedProcesses: [],
          }),
        ),
    });
    fireEvent.click(rowBox(OCCUPIED_ROW.path));
    fireEvent.click(rowBox(FREE_ROW.path));
    fireEvent.click(screen.getByText("清理已选"));

    const panel = await screen.findByTestId("cleanup-preflight");
    expect(panel.textContent).toContain("全部被占用");
    fireEvent.click(within(panel).getByText("跳过被占用项"));
    await waitFor(() =>
      expect(screen.getByText(/本次所选条目全部被占用，已停止清理/)).toBeInTheDocument(),
    );
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_dry_run")).toBe(false);
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(false);
    expect(
      mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_close_locking_processes"),
    ).toBe(false);
  });

  it("关闭占用进程：取消确认不调命令；确认后显示进度并重新 DryRun 用新 token 清理", async () => {
    let emit: ((e: { payload: { elapsedSecs: number } }) => void) | null = null;
    mockedListen.mockImplementation((async (_evt: string, cb: never) => {
      emit = cb;
      return () => {};
    }) as never);
    let resolveClose: ((value: unknown) => void) | undefined;
    await renderTwoRows({
      cleanup_close_locking_processes: () =>
        new Promise((resolve) => {
          resolveClose = resolve;
        }),
      cleanup_dry_run: () =>
        Promise.resolve(
          ok({
            totalItems: 2,
            totalBytes: 768,
            breakdown: [{ moduleCode: "temp", category: "temp_log", bytes: 768 }],
            blockedByL3: [],
            dryRunToken: "tok-after-close",
          }),
        ),
      cleanup_execute: () =>
        Promise.resolve(
          ok({
            results: [],
            deletedCount: 2,
            failedCount: 0,
            alreadyGoneCount: 0,
            bytesFreedTotal: 768,
          }),
        ),
    });
    fireEvent.click(rowBox(OCCUPIED_ROW.path));
    fireEvent.click(rowBox(FREE_ROW.path));
    fireEvent.click(screen.getByText("清理已选"));
    const panel = await screen.findByTestId("cleanup-preflight");

    // 1) 关闭确认框取消：不调关闭命令，预检面板仍在
    const confirmMock = vi.mocked(window.confirm);
    confirmMock.mockReturnValue(false);
    fireEvent.click(within(panel).getByText("关闭占用进程并继续"));
    await waitFor(() =>
      expect(
        mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_close_locking_processes"),
      ).toBe(false),
    );
    expect(screen.getByTestId("cleanup-preflight")).toBeInTheDocument();

    // 2) 再次确认并放行：确认文案含进程清单与数据丢失提示
    confirmMock.mockClear();
    confirmMock.mockReturnValue(true);
    fireEvent.click(within(panel).getByText("关闭占用进程并继续"));
    const closeConfirm = confirmMock.mock.calls.find(([t]) => String(t).includes("即将请求关闭"));
    expect(String(closeConfirm?.[0])).toContain("notepad.exe (PID 5678)");
    expect(String(closeConfirm?.[0])).toContain("未保存的数据可能丢失");

    await waitFor(() =>
      expect(
        mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_close_locking_processes"),
      ).toBe(true),
    );
    const closeCall = mockedInvoke.mock.calls.find(
      ([cmd]) => cmd === "cleanup_close_locking_processes",
    );
    expect(closeCall?.[1]).toEqual({ itemIds: [121] });

    // 3) 关闭期间进度条复用 shutdown://progress
    await waitFor(() => expect(emit).not.toBeNull());
    act(() => emit!({ payload: { elapsedSecs: 5 } }));
    expect(
      await screen.findByText(/正在关闭进程… 已等 5s（最多 30s）/),
    ).toBeInTheDocument();

    // 4) 关闭成功后必须重新 DryRun（全量集合）并用新 token 执行
    act(() => {
      resolveClose?.(ok({ closed: [NOTEPAD], refused: [], failedPaths: [] }));
    });
    await waitFor(() =>
      expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(true),
    );
    const dryCall = mockedInvoke.mock.calls.find(([cmd]) => cmd === "cleanup_dry_run");
    expect(dryCall?.[1]).toEqual({ itemIds: [121, 122] });
    const execCall = mockedInvoke.mock.calls.find(([cmd]) => cmd === "cleanup_execute");
    expect(execCall?.[1]).toEqual({
      itemIds: [121, 122],
      dryRunToken: "tok-after-close",
    });
  });

  it("预检发现受保护进程时清晰展示拒绝原因并禁用关闭，不触发关闭/删除", async () => {
    await renderTwoRows({
      cleanup_preflight: () =>
        Promise.resolve(
          ok({
            totalItems: 2,
            occupiedItems: [
              {
                itemId: 121,
                path: OCCUPIED_ROW.path,
                processes: [EXPLORER],
                refused: [{ pid: 4321, appName: "explorer.exe", reason: "protected process" }],
              },
            ],
            occupiedItemIds: [121],
            remainingItemIds: [122],
            allOccupied: false,
            refusedProcesses: [
              { pid: 4321, appName: "explorer.exe", reason: "protected process" },
            ],
          }),
        ),
    });
    fireEvent.click(rowBox(OCCUPIED_ROW.path));
    fireEvent.click(screen.getByText("清理已选"));
    const panel = await screen.findByTestId("cleanup-preflight");
    const refusedBox = within(panel).getByTestId("preflight-refused");
    expect(refusedBox.textContent).toContain("explorer.exe (PID 4321)");
    expect(refusedBox.textContent).toContain("protected process");
    const closeBtn = within(panel).getByText("关闭占用进程并继续") as HTMLButtonElement;
    expect(closeBtn.disabled).toBe(true);
    expect(
      mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_close_locking_processes"),
    ).toBe(false);
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(false);
  });

  it("关闭命令返回护栏拒绝时展示拒绝原因且绝不执行清理", async () => {
    await renderTwoRows({
      cleanup_close_locking_processes: () =>
        Promise.resolve(
          ok({
            closed: [],
            refused: [{ pid: 4321, appName: "explorer.exe", reason: "protected process" }],
            failedPaths: [],
          }),
        ),
    });
    fireEvent.click(rowBox(OCCUPIED_ROW.path));
    fireEvent.click(rowBox(FREE_ROW.path));
    fireEvent.click(screen.getByText("清理已选"));
    const panel = await screen.findByTestId("cleanup-preflight");
    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(within(panel).getByText("关闭占用进程并继续"));

    await waitFor(() =>
      expect(
        screen.getByText(/关闭占用进程未完成：因存在受保护或未知进程/),
      ).toBeInTheDocument(),
    );
    expect(document.body.textContent).toContain("explorer.exe（protected process）");
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_dry_run")).toBe(false);
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(false);
  });

  it("关闭命令返回失败路径时不继续清理并展示失败路径", async () => {
    await renderTwoRows({
      cleanup_close_locking_processes: () =>
        Promise.resolve(ok({ closed: [], refused: [], failedPaths: [OCCUPIED_ROW.path] })),
    });
    fireEvent.click(rowBox(OCCUPIED_ROW.path));
    fireEvent.click(screen.getByText("清理已选"));
    const panel = await screen.findByTestId("cleanup-preflight");
    vi.mocked(window.confirm).mockReturnValue(true);
    fireEvent.click(within(panel).getByText("关闭占用进程并继续"));

    await waitFor(() =>
      expect(
        screen.getByText(/关闭占用进程未完成：部分路径关闭占用进程失败/),
      ).toBeInTheDocument(),
    );
    expect(document.body.textContent).toContain(OCCUPIED_ROW.path);
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_dry_run")).toBe(false);
    expect(mockedInvoke.mock.calls.some(([cmd]) => cmd === "cleanup_execute")).toBe(false);
  });
});
