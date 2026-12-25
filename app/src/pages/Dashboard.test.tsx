// task-065：WinSxS 组件存储卡片的交互回归用例。
//
// 为什么放组件级：本机 WebView2 渲染进程起不来（详见 docs/test-reports/ 历史
// 报告的环境限制），真机点击取证拿不到；而 WinSxS 清理会真的删组件存储、
// 还会弹 UAC，**恰恰不能**为了取证反复真跑。所以：
//   - 「UI 渲染 + 确认框 + 2007 重试」这些纯前端路径用 jsdom 固化（本文件）；
//   - 「DISM 真的跑起来」那条由任务书的真机/打包冒烟覆盖。
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, fireEvent, cleanup, act } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import Dashboard, { type FullScanResult } from "./Dashboard";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

const mockedInvoke = vi.mocked(invoke);
const mockedListen = vi.mocked(listen);

const GB = 1024 ** 3;
const MB = 1024 ** 2;

const ok = (data: unknown) => ({ code: 0, message: "ok", data });

/** 与 engine WinsxsAnalysis（camelCase）对齐的样例。 */
const ANALYSIS = {
  lastCleanup: "2021-03-15 08:21:46",
  reclaimablePackages: 2,
  actualSizeBytes: 7.36 * GB,
  backupsAndDisabledBytes: 1.2 * GB,
  cacheAndTempBytes: 30.15 * MB,
  reclaimableBytes: 1.2 * GB,
  recommendedCleanup: true,
  parsed: true,
  rawOutput: "Actual Size of Component Store : 7.36 GB",
};

const NOTHING_TO_CLEAN = {
  ...ANALYSIS,
  reclaimablePackages: 0,
  reclaimableBytes: 0,
  recommendedCleanup: false,
};

const CLEAN_RESULT = {
  ok: true,
  exitCode: 0,
  restorePointSeq: 42,
  outputTail: "The operation completed successfully.",
  lineCount: 7,
};

interface WinsxsProgress {
  seq: number;
  line: string;
}

/** 捕获 winsxs://progress 的监听回调，让用例可以「假装 DISM 吐了一行」。 */
let progressHandlers: Array<(e: { payload: WinsxsProgress }) => void> = [];

function mockInvoke(overrides: Record<string, () => Promise<unknown>> = {}) {
  mockedInvoke.mockImplementation(((cmd: string) => {
    if (overrides[cmd]) return overrides[cmd]();
    if (cmd === "audit_log_stats") {
      return Promise.resolve(
        ok({ totalBytesFreed: 0, successCount: 0, failedCount: 0, sessionCount: 0 })
      );
    }
    if (cmd === "drive_usage") {
      return Promise.resolve(ok({ totalBytes: 0, usedBytes: 0, freeBytes: 0 }));
    }
    // task-077：多盘环形图的数据源。默认给两个盘，老用例顺带覆盖「多盘渲染」。
    if (cmd === "drive_list") {
      return Promise.resolve(
        ok([
          { letter: "C", totalBytes: 100 * GB, freeBytes: 40 * GB },
          { letter: "D", totalBytes: 200 * GB, freeBytes: 20 * GB },
        ])
      );
    }
    if (cmd === "cleanup_stats_trend") return Promise.resolve(ok([]));
    return Promise.resolve(ok(null));
  }) as unknown as typeof invoke);
}

/** 取出某个命令的全部调用实参。 */
function callsOf(cmd: string): Array<Record<string, unknown> | undefined> {
  return mockedInvoke.mock.calls
    .filter(([c]) => c === cmd)
    .map(([, args]) => args as Record<string, unknown> | undefined);
}

beforeEach(() => {
  mockedInvoke.mockReset();
  mockedListen.mockReset();
  progressHandlers = [];
  mockedListen.mockImplementation((async (
    event: string,
    handler: (e: { payload: WinsxsProgress }) => void
  ) => {
    if (event === "winsxs://progress") progressHandlers.push(handler);
    return () => {};
  }) as unknown as typeof listen);
  vi.spyOn(window, "confirm").mockReturnValue(true);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("WinSxS 组件存储卡片", () => {
  it("挂载时不自动分析（避免一进页面就弹 UAC）", async () => {
    mockInvoke();
    render(<Dashboard />);

    // 按钮在 = 卡片渲染好了；关键是没有自动发起分析
    expect(await screen.findByText("分析组件存储")).toBeTruthy();
    expect(callsOf("winsxs_analyze")).toHaveLength(0);
  });

  it("分析后显示可清理空间、可回收包数与 DISM 建议", async () => {
    mockInvoke({ winsxs_analyze: () => Promise.resolve(ok(ANALYSIS)) });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));

    // formatBytes(1.2 GB) = "1.2 GB"
    expect(await screen.findByText("1.2 GB")).toBeTruthy();
    expect(screen.getByText("可回收包")).toBeTruthy();
    expect(screen.getByText("建议清理")).toBeTruthy();
    expect(screen.getByText("2021-03-15 08:21:46")).toBeTruthy();
    expect(screen.getByText("立即清理")).toBeTruthy();
  });

  it("分析失败时展示 DISM 的真实原因，且不留旧结果", async () => {
    mockInvoke({
      winsxs_analyze: () => Promise.reject("DISM 分析失败（退出码 740）：需要提升权限"),
    });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));

    expect(await screen.findByText("分析失败")).toBeTruthy();
    expect(screen.getByText(/退出码 740/)).toBeTruthy();
    // 失败后不该还挂着「立即清理」按钮（旧结果会误导用户）
    expect(screen.queryByText("立即清理")).toBeNull();
  });

  it("没有可回收组件时「立即清理」禁用并给出说明", async () => {
    mockInvoke({ winsxs_analyze: () => Promise.resolve(ok(NOTHING_TO_CLEAN)) });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));
    const btn = (await screen.findByText("立即清理")) as HTMLButtonElement;

    expect(btn.disabled).toBe(true);
    expect(screen.getByText("当前没有可回收的组件，无需清理。")).toBeTruthy();
  });

  it("点「立即清理」先弹确认，确认后调 winsxs_cleanup 并展示结果", async () => {
    mockInvoke({
      winsxs_analyze: () => Promise.resolve(ok(ANALYSIS)),
      winsxs_cleanup: () => Promise.resolve(ok(CLEAN_RESULT)),
    });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));
    fireEvent.click(await screen.findByText("立即清理"));

    await waitFor(() => expect(window.confirm).toHaveBeenCalled());
    expect(await screen.findByText("组件存储清理完成")).toBeTruthy();
    expect(screen.getByText(/系统还原点 #42/)).toBeTruthy();
    expect(screen.getByText(/7 行 DISM 输出/)).toBeTruthy();
    expect(callsOf("winsxs_cleanup")).toEqual([{ skipRestorePoint: false }]);
  });

  it("用户取消确认时完全不调用清理命令", async () => {
    vi.mocked(window.confirm).mockReturnValue(false);
    mockInvoke({
      winsxs_analyze: () => Promise.resolve(ok(ANALYSIS)),
      winsxs_cleanup: () => Promise.resolve(ok(CLEAN_RESULT)),
    });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));
    fireEvent.click(await screen.findByText("立即清理"));

    await waitFor(() => expect(window.confirm).toHaveBeenCalled());
    expect(callsOf("winsxs_cleanup")).toHaveLength(0);
    expect(screen.queryByText("组件存储清理完成")).toBeNull();
  });

  it("还原点创建失败（2007）时二次确认，同意后带 skipRestorePoint 重调", async () => {
    let round = 0;
    mockInvoke({
      winsxs_analyze: () => Promise.resolve(ok(ANALYSIS)),
      winsxs_cleanup: () => {
        round += 1;
        return Promise.resolve(
          round === 1
            ? { code: 2007, message: "系统还原点创建失败", data: null }
            : ok({ ...CLEAN_RESULT, restorePointSeq: null })
        );
      },
    });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));
    fireEvent.click(await screen.findByText("立即清理"));

    expect(await screen.findByText("组件存储清理完成")).toBeTruthy();
    // 第一次确认（清理）+ 第二次确认（还原点失败是否继续）
    expect(window.confirm).toHaveBeenCalledTimes(2);
    expect(callsOf("winsxs_cleanup")).toEqual([
      { skipRestorePoint: false },
      { skipRestorePoint: true },
    ]);
    // 跳过还原点时如实显示「未创建」，不能伪装成建成了
    expect(screen.getByText(/本次未创建系统还原点/)).toBeTruthy();
  });

  it("还原点失败后用户选择取消，不重试并提示未执行", async () => {
    vi.mocked(window.confirm).mockReturnValueOnce(true).mockReturnValueOnce(false);
    mockInvoke({
      winsxs_analyze: () => Promise.resolve(ok(ANALYSIS)),
      winsxs_cleanup: () => Promise.resolve({ code: 2007, message: "系统还原点创建失败", data: null }),
    });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));
    fireEvent.click(await screen.findByText("立即清理"));

    expect(await screen.findByText("清理未完成")).toBeTruthy();
    expect(screen.getByText(/已取消：系统还原点创建失败/)).toBeTruthy();
    // 只调了一次（用户拒绝后不再重试）
    expect(callsOf("winsxs_cleanup")).toHaveLength(1);
  });

  it("清理过程中把 DISM 输出行实时铺出来", async () => {
    let resolveClean: (v: unknown) => void = () => {};
    const pending = new Promise((r) => {
      resolveClean = r;
    });
    mockInvoke({
      winsxs_analyze: () => Promise.resolve(ok(ANALYSIS)),
      winsxs_cleanup: () => pending,
    });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("分析组件存储"));
    fireEvent.click(await screen.findByText("立即清理"));

    // 订阅建好之前不会有进度面板；等 listen 被调用
    await waitFor(() => expect(progressHandlers).toHaveLength(1));
    expect(await screen.findByText(/正在创建系统还原点/)).toBeTruthy();

    act(() => {
      progressHandlers[0]({ payload: { seq: 0, line: "Cleaning up component store" } });
    });
    expect(await screen.findByText("Cleaning up component store")).toBeTruthy();

    await act(async () => {
      resolveClean(ok(CLEAN_RESULT));
      await pending;
    });
    expect(await screen.findByText("组件存储清理完成")).toBeTruthy();
  });
});

// ===================== task-073：趋势图折线增强 =====================
//
// 为什么在组件级测：折线是纯 SVG 计算（补零、平滑路径、Y 轴缩放），
// 本机 WebView2 起不来拿不到真机截图，用 jsdom 把「结构 + 交互」钉死，
// 视觉上的曲线形状由真机冒烟兜。
//
// 断言只依赖「数量 / 存在性 / 调用实参」，不依赖具体日期——
// 否则用例会随运行日期漂移。

/** 造一份只含指定天数的后端返回（后端只返回有记录的日子）。 */
const trendOf = (rows: Array<{ day: string; bytesFreed: number }>) => rows;

describe("趋势图（task-073 折线）", () => {
  it("默认渲染近 30 天折线图（有数据时画 path，槽位铺满 30 天）", async () => {
    // 给一天有数据：折线必须真的画出来（空数据不画 path，见「全 0」那条）
    const today = new Date();
    const key = `${today.getFullYear()}-${String(today.getMonth() + 1).padStart(2, "0")}-${String(
      today.getDate()
    ).padStart(2, "0")}`;
    mockInvoke({
      cleanup_stats_trend: () => Promise.resolve(ok(trendOf([{ day: key, bytesFreed: 3 * MB }]))),
    });
    render(<Dashboard />);

    const svg = await screen.findByTestId("trend-line");
    // 折线的标志是 <path>；柱状图原来是一堆 <rect>（现在只剩透明命中区）
    expect(svg.querySelector("path")).not.toBeNull();
    expect(screen.getByText("最近 30 天释放趋势")).toBeTruthy();
    // 30 个命中区 = 按日历铺满 30 天
    expect(screen.getAllByTestId(/^trend-hit-/)).toHaveLength(30);
  });

  it("切到近 7 天后按 days=7 重新查询，且槽位数变 7", async () => {
    mockInvoke({ cleanup_stats_trend: () => Promise.resolve(ok([])) });
    render(<Dashboard />);
    await screen.findByTestId("trend-line");

    fireEvent.click(screen.getByText("近 7 天"));

    await waitFor(() => {
      const calls = callsOf("cleanup_stats_trend");
      expect(calls[calls.length - 1]).toMatchObject({ days: 7 });
    });
    expect(screen.getByText("最近 7 天释放趋势")).toBeTruthy();
    expect(screen.getAllByTestId(/^trend-hit-/)).toHaveLength(7);
  });

  it("切到近 90 天：槽位铺满 90 个（不是只画有记录的那几天）", async () => {
    // 后端只返回 2 天有记录——若按返回数组画，只会有 2 个点
    mockInvoke({
      cleanup_stats_trend: () =>
        Promise.resolve(
          ok(
            trendOf([
              { day: "2026-10-01", bytesFreed: 1024 },
              { day: "2026-10-20", bytesFreed: 2048 },
            ])
          )
        ),
    });
    render(<Dashboard />);
    await screen.findByTestId("trend-line");

    fireEvent.click(screen.getByText("近 90 天"));

    await waitFor(() => {
      expect(screen.getAllByTestId(/^trend-hit-/)).toHaveLength(90);
    });
  });

  it("悬停某个槽位时出现该日期的数值提示", async () => {
    mockInvoke({ cleanup_stats_trend: () => Promise.resolve(ok([])) });
    render(<Dashboard />);
    await screen.findByTestId("trend-line");

    expect(screen.queryByTestId("trend-tooltip")).toBeNull();

    const hits = screen.getAllByTestId(/^trend-hit-/);
    fireEvent.mouseEnter(hits[hits.length - 1]);

    const tip = await screen.findByTestId("trend-tooltip");
    // 提示里要有日期和数值两部分（格式：YYYY-MM-DD · X B）
    expect(tip.textContent).toMatch(/\d{4}-\d{2}-\d{2}/);
    expect(tip.textContent).toContain("·");
  });

  it("全范围都没有清理记录时不画折线，只显示占位文案", async () => {
    mockInvoke({ cleanup_stats_trend: () => Promise.resolve(ok([])) });
    render(<Dashboard />);

    const svg = await screen.findByTestId("trend-line");
    // 全 0 时画一条贴基线的实线会被误读成「有数据」，所以不画 path
    expect(svg.querySelector("path")).toBeNull();
    expect(screen.getByText("暂无清理记录")).toBeTruthy();
  });

  it("查询失败时显示失败文案，不假装成「暂无记录」", async () => {
    mockInvoke({
      cleanup_stats_trend: () => Promise.reject(new Error("db locked")),
    });
    render(<Dashboard />);

    expect(await screen.findByText(/趋势数据加载失败/)).toBeTruthy();
  });
});

// ===================== task-077：多盘环形图 =====================

describe("多盘环形图（task-077）", () => {
  it("每个固定盘一个环，各自显示已用/总量", async () => {
    mockInvoke();
    render(<Dashboard />);

    // 两个盘的标题都在
    expect(await screen.findByText("C 盘")).toBeTruthy();
    expect(screen.getByText("D 盘")).toBeTruthy();

    // C: 100GB 中 40GB 可用 → 已用 60% ; D: 200GB 中 20GB 可用 → 已用 90%
    // 用 aria-label 定位每个环（百分比文本会重复，不能靠它区分）
    expect(screen.getByLabelText("C 盘空间使用率")).toBeTruthy();
    expect(screen.getByLabelText("D 盘空间使用率")).toBeTruthy();
    expect(screen.getByText("60%")).toBeTruthy();
    expect(screen.getByText("90%")).toBeTruthy();

    // D 盘 90% ≥ 85% 要提示空间紧张
    expect(screen.getByText("空间紧张，建议尽快清理")).toBeTruthy();
  });

  it("只调一次 drive_list，不为每个盘再调 drive_usage", async () => {
    // 这是 task-077 的实现选择：drive_list 自带 total/free，N 个盘不该发 N+1 次 IPC
    mockInvoke();
    render(<Dashboard />);

    await screen.findByText("C 盘");
    expect(callsOf("drive_list")).toHaveLength(1);
    expect(callsOf("drive_usage")).toHaveLength(0);
  });

  it("容量查不到（totalBytes=0）时显示「容量未知」而不是 0% 的空环", async () => {
    // GetDiskFreeSpaceExW 失败时后端仍返回这个盘、容量记 0。
    // 画成 0% 会被读成「这个盘是空的」，真相是「查不到」。
    mockInvoke({
      drive_list: () => Promise.resolve(ok([{ letter: "E", totalBytes: 0, freeBytes: 0 }])),
    });
    render(<Dashboard />);

    expect(await screen.findByText("E 盘")).toBeTruthy();
    expect(screen.getByText("容量未知（查询失败）")).toBeTruthy();
  });

  it("drive_list 失败时整块不渲染（不显示假环）", async () => {
    mockInvoke({ drive_list: () => Promise.reject("enum failed") });
    render(<Dashboard />);

    // 等趋势图那块渲染完，确认磁盘卡片确实没出现
    await screen.findByText(/最近 30 天/);
    expect(screen.queryByText("磁盘空间")).toBeNull();
  });
});

// ===================== issue #55：一键全量扫描结果闭环 =====================

const FINISHED_SCAN: FullScanResult = {
  sessionId: 42,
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

describe("一键全量扫描结果闭环（issue #55）", () => {
  it("扫描成功完成后自动回调进入结果页", async () => {
    mockInvoke({ scan_start: () => Promise.resolve(ok(FINISHED_SCAN)) });
    const onScanResult = vi.fn();
    render(<Dashboard onScanResult={onScanResult} />);

    fireEvent.click(await screen.findByText("开始扫描"));

    await waitFor(() => expect(onScanResult).toHaveBeenCalledWith(FINISHED_SCAN, true));
    expect(callsOf("scan_start")).toEqual([{ scope: "full", targetDrive: null }]);
  });

  it("取消扫描时停留仪表盘、保留结果并提供手动查看入口", async () => {
    const cancelled: FullScanResult = {
      ...FINISHED_SCAN,
      status: "cancelled",
      summary: { ...FINISHED_SCAN.summary!, cancelled: true },
    };
    mockInvoke({ scan_start: () => Promise.resolve(ok(cancelled)) });
    const onScanResult = vi.fn();
    render(<Dashboard onScanResult={onScanResult} />);

    fireEvent.click(await screen.findByText("开始扫描"));

    expect(await screen.findByText("扫描已取消，已取得的结果保留。")).toBeTruthy();
    expect(onScanResult).toHaveBeenCalledWith(cancelled, false);
    expect(onScanResult).not.toHaveBeenCalledWith(cancelled, true);

    fireEvent.click(screen.getByText("查看已取得结果"));
    expect(onScanResult).toHaveBeenLastCalledWith(cancelled, true);
  });

  it("扫描失败时不自动跳转，提供查看已保留结果入口", async () => {
    const failed: FullScanResult = {
      sessionId: 43,
      status: "failed",
      summary: null,
      error: "AllScriptsFailed(5)",
    };
    mockInvoke({ scan_start: () => Promise.resolve(ok(failed)) });
    const onScanResult = vi.fn();
    render(<Dashboard onScanResult={onScanResult} />);

    fireEvent.click(await screen.findByText("开始扫描"));

    expect(await screen.findByText("扫描失败")).toBeTruthy();
    expect(onScanResult).toHaveBeenCalledWith(failed, false);
    expect(onScanResult).not.toHaveBeenCalledWith(failed, true);

    fireEvent.click(screen.getByText("查看已保留结果"));
    expect(onScanResult).toHaveBeenLastCalledWith(failed, true);
  });

  it("取消按钮只置位后端取消标志，界面立即进入正在停止状态", async () => {
    let resolveScan: (v: unknown) => void = () => {};
    const pending = new Promise((r) => {
      resolveScan = r;
    });
    mockInvoke({
      scan_start: () => pending,
      scan_cancel: () => Promise.resolve(ok(true)),
    });
    render(<Dashboard />);

    fireEvent.click(await screen.findByText("开始扫描"));
    fireEvent.click(await screen.findByText("取消扫描"));

    expect(await screen.findByText("正在停止…")).toBeTruthy();
    await waitFor(() => expect(callsOf("scan_cancel")).toHaveLength(1));

    await act(async () => {
      resolveScan(ok({ ...FINISHED_SCAN, status: "cancelled" }));
      await pending;
    });
  });

  it("IPC 失败时显示失败原因且不触发自动跳转", async () => {
    mockInvoke({ scan_start: () => Promise.reject(new Error("ipc down")) });
    const onScanResult = vi.fn();
    const onViewResults = vi.fn();
    render(<Dashboard onScanResult={onScanResult} onViewResults={onViewResults} />);

    fireEvent.click(await screen.findByText("开始扫描"));

    expect(await screen.findByText(/ipc down/)).toBeTruthy();
    expect(onScanResult).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText("查看清理列表"));
    expect(onViewResults).toHaveBeenCalledTimes(1);
  });
});
