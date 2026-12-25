// task-068：注册表健康中心的渲染与三条安全边界用例。
//
// 重点断言：
//   ① 三个分类 tab 都在，且带数量；
//   ② **L3 项没有勾选框**（系统组件/安全软件不给删的机会）；
//   ③ 卸载残留 / 计划任务两个 tab 完全没有勾选框；
//   ④ 删除前必须 confirm，取消时一个 IPC 都不发；
//   ⑤ 删除结果必须显示**备份文件路径**（不告诉用户备份在哪等于没备份）；
//   ⑥ 计划任务目录读不到时说明「需要管理员权限」，而不是「没有计划任务」。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, waitFor, fireEvent, cleanup } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import RegistryHealth from "./RegistryHealth";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const mockedInvoke = vi.mocked(invoke);
const ok = (data: unknown) => ({ code: 0, message: "ok", data });

const RUN_L2_MISSING = {
  name: "GhostLauncher",
  path: "D:\\OldGame\\launcher.exe",
  category: "run",
  riskLevel: "L2",
  recommendation: "启动项指向的程序文件已不存在，大概率是卸载残留，可以删除",
  registryKey: "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
  valueName: "GhostLauncher",
  exists: false,
  deletable: true,
};

const RUN_L2_OK = {
  name: "Everything",
  path: "D:\\everything\\Everything.exe -startup",
  category: "run",
  riskLevel: "L2",
  recommendation: "第三方开机启动项。删除后该程序不再自动启动",
  registryKey: "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
  valueName: "Everything",
  exists: true,
  deletable: true,
};

const RUN_L3 = {
  name: "SecurityHealth",
  path: "%windir%\\system32\\SecurityHealthSystray.exe",
  category: "run",
  riskLevel: "L3",
  recommendation: "安全软件启动项，删除会降低防护。本工具不代删",
  registryKey: "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
  valueName: "SecurityHealth",
  exists: true,
  deletable: false,
};

const RUN_HKLM_L2 = {
  name: "HklmApp",
  path: "C:\\Program Files\\HklmApp\\app.exe",
  category: "run",
  riskLevel: "L2",
  recommendation: "第三方开机启动项。删除后该程序不再自动启动",
  registryKey: "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
  valueName: "HklmApp",
  exists: true,
  deletable: true,
};

const UNINSTALL_ITEM = {
  name: "Google Chrome",
  path: "C:\\Program Files (x86)\\Chromebrowser",
  category: "uninstall",
  riskLevel: "L2",
  recommendation: "注册表记录的安装目录已不存在。本工具不代删注册表键",
  registryKey: "HKLM\\Software\\...\\Uninstall\\{chrome}",
  valueName: "",
  exists: false,
  deletable: false,
};

const TASK_ITEM = {
  name: "MyAppUpdate",
  path: "C:\\Nope\\updater.exe --silent",
  category: "task",
  riskLevel: "L2",
  recommendation: "任务指向的程序已不存在，可能是卸载残留。本工具不代删计划任务",
  registryKey: "C:\\Windows\\System32\\Tasks\\MyAppUpdate.xml",
  valueName: "",
  exists: false,
  deletable: false,
};

const REPORT = {
  runItems: [RUN_L2_MISSING, RUN_L2_OK, RUN_L3],
  uninstallItems: [UNINSTALL_ITEM],
  taskItems: [TASK_ITEM],
  taskScanAvailable: true,
  elapsedMs: 62,
};

const DELETE_OK = {
  deleted: ["GhostLauncher"],
  failed: [],
  backups: ["C:\\Users\\An\\AppData\\Roaming\\com.and0114.cclean\\registry_backups\\HKCU-Software-...-Run-1700000000.reg"],
};

function mockInvoke(overrides: Record<string, () => Promise<unknown>> = {}) {
  mockedInvoke.mockImplementation(((cmd: string) => {
    if (overrides[cmd]) return overrides[cmd]();
    if (cmd === "registry_health_scan") return Promise.resolve(ok(REPORT));
    if (cmd === "registry_health_delete") return Promise.resolve(ok(DELETE_OK));
    return Promise.resolve(ok(null));
  }) as unknown as typeof invoke);
}

function callsOf(cmd: string): Array<Record<string, unknown> | undefined> {
  return mockedInvoke.mock.calls
    .filter(([c]) => c === cmd)
    .map(([, args]) => args as Record<string, unknown> | undefined);
}

beforeEach(() => {
  mockedInvoke.mockReset();
  vi.spyOn(window, "confirm").mockReturnValue(true);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("注册表健康中心", () => {
  it("挂载即扫描，三个分类 tab 带数量", async () => {
    mockInvoke();
    render(<RegistryHealth />);

    await waitFor(() => expect(callsOf("registry_health_scan")).toHaveLength(1));
    expect(await screen.findByText("启动项（3）")).toBeTruthy();
    expect(screen.getByText("卸载残留（1）")).toBeTruthy();
    expect(screen.getByText("计划任务（1）")).toBeTruthy();
    // 顶部要点出「几个启动项的文件已不存在」
    expect(screen.getByText(/1 个启动项指向的文件已不存在/)).toBeTruthy();
  });

  it("启动项列表显示名称 / 命令 / 风险 / 建议", async () => {
    mockInvoke();
    render(<RegistryHealth />);

    expect(await screen.findByText("GhostLauncher")).toBeTruthy();
    expect(screen.getByText("D:\\OldGame\\launcher.exe")).toBeTruthy();
    // 「文件已不存在」徽标只在 missing 那行出现
    expect(screen.getByText("文件已不存在")).toBeTruthy();
    expect(screen.getAllByText("L2 需确认")).toHaveLength(2);
    expect(screen.getByText("L3 禁删")).toBeTruthy();
    expect(screen.getByText(/大概率是卸载残留/)).toBeTruthy();
  });

  it("L3 项没有勾选框（系统组件/安全软件不给删的机会）", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("SecurityHealth");

    // 三条启动项里只有两条 deletable → 只有两个勾选框
    const boxes = screen.getAllByRole("checkbox");
    expect(boxes).toHaveLength(2);
    // SecurityHealth 那一行不该有 checkbox
    expect(screen.queryByLabelText("选择 SecurityHealth")).toBeNull();
    expect(screen.getByLabelText("选择 GhostLauncher")).toBeTruthy();
  });

  it("卸载残留 tab 只读：没有勾选框也没有删除按钮", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("启动项（3）");

    fireEvent.click(screen.getByText("卸载残留（1）"));

    expect(await screen.findByText("Google Chrome")).toBeTruthy();
    expect(screen.queryAllByRole("checkbox")).toHaveLength(0);
    expect(screen.queryByRole("button", { name: /删除/ })).toBeNull();
    expect(screen.getAllByText(/本工具不代删注册表键/).length).toBeGreaterThan(0);
  });

  it("计划任务 tab 只读，且说明不代删", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("启动项（3）");

    fireEvent.click(screen.getByText("计划任务（1）"));

    expect(await screen.findByText("MyAppUpdate")).toBeTruthy();
    expect(screen.queryAllByRole("checkbox")).toHaveLength(0);
    expect(screen.getAllByText(/本工具不代删计划任务/).length).toBeGreaterThan(0);
  });

  it("计划任务目录读不到时提示「需要管理员权限」，而不是「没有计划任务」", async () => {
    mockInvoke({
      registry_health_scan: () =>
        Promise.resolve(
          ok({ ...REPORT, taskItems: [], taskScanAvailable: false })
        ),
    });
    render(<RegistryHealth />);
    await screen.findByText("启动项（3）");

    fireEvent.click(screen.getByText("计划任务（0）"));

    expect(await screen.findByText(/需要管理员权限/)).toBeTruthy();
    // 关键：不能说「没有计划任务」——那是骗用户
    expect(screen.queryByText("没有发现计划任务。")).toBeNull();
  });

  it("默认不勾选，勾选后出现「删除并备份」按钮", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    expect(screen.queryByRole("button", { name: /删除并备份/ })).toBeNull();

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));

    expect(await screen.findByText("删除并备份（1 项）")).toBeTruthy();
  });

  it("取消确认时一个 IPC 都不发", async () => {
    vi.mocked(window.confirm).mockReturnValue(false);
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    await waitFor(() => expect(window.confirm).toHaveBeenCalled());
    expect(callsOf("registry_health_delete")).toHaveLength(0);
  });

  it("确认后调用 delete，实参是 RunTarget 数组（拆出 root/subkey）", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    await waitFor(() => expect(callsOf("registry_health_delete")).toHaveLength(1));
    expect(callsOf("registry_health_delete")[0]).toEqual({
      targets: [
        {
          root: "HKCU",
          subkey: "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
          valueName: "GhostLauncher",
        },
      ],
    });
  });

  it("结果里必须显示备份文件路径", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    expect(await screen.findByText(/已删除 1 个启动项/)).toBeTruthy();
    expect(screen.getByText(/备份文件（双击即可还原）/)).toBeTruthy();
    expect(screen.getByText(/registry_backups/)).toBeTruthy();
  });

  it("2002（L3 红线）时给出明确提示", async () => {
    mockInvoke({
      registry_health_delete: () =>
        Promise.resolve({ code: 2002, message: "检测到受保护路径，操作已拒绝（L3 红线）", data: null }),
    });
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    expect(await screen.findByText("未能删除")).toBeTruthy();
    expect(screen.getByText(/安全红线/)).toBeTruthy();
  });

  it("扫描失败时展示原因，不留旧列表", async () => {
    mockedInvoke.mockImplementation(((cmd: string) => {
      if (cmd === "registry_health_scan") return Promise.reject("注册表读取失败：拒绝访问");
      return Promise.resolve(ok(null));
    }) as unknown as typeof invoke);

    render(<RegistryHealth />);

    expect(await screen.findByText("扫描失败")).toBeTruthy();
    expect(screen.getByText(/拒绝访问/)).toBeTruthy();
    expect(screen.queryByText("GhostLauncher")).toBeNull();
  });
});

// ===== task-082：命令列横向滚动 =====
//
// 命令常常长到几百字符（带一堆 `--flag=value`），折行会把每行撑成好几行，
// 整张表失去可读性。改成「一行 + 横向滚动 + hover 看完整」。

describe("命令列横向滚动（task-082）", () => {
  it("命令列包了一层可横向滚动的容器（overflow-x 写在 td 上不生效）", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("Everything");

    const cell = screen.getByText("D:\\everything\\Everything.exe -startup");
    // 文本在 div 里，div 才是滚动容器；td 本身没有 overflow
    const box = cell.tagName === "DIV" ? cell : cell.querySelector("div");
    expect(box).toBeTruthy();
    expect(box!.style.maxWidth).toBe("300px");
    expect(box!.style.overflowX).toBe("auto");
    expect(box!.style.whiteSpace).toBe("nowrap");
  });

  it("hover 显示完整命令（title 挂在 td 上，不再挂注册表键）", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("Everything");

    const cell = screen.getByText("D:\\everything\\Everything.exe -startup");
    const td = cell.closest("td");
    expect(td?.getAttribute("title")).toBe("D:\\everything\\Everything.exe -startup");
  });

  it("注册表键没丢——挪到了名称列（原来挂在命令列 title 上，答非所问）", async () => {
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("Everything");

    const nameTd = screen.getByText("Everything").closest("td");
    expect(nameTd?.getAttribute("title")).toContain("CurrentVersion\\Run");
  });
});

describe("issue #56：逐项确认与提权失败提示", () => {
  it("批量删除逐项确认：第二项取消时只提交第一项", async () => {
    vi.mocked(window.confirm)
      .mockReturnValueOnce(true)
      .mockReturnValueOnce(false);
    mockInvoke();
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByLabelText("选择 Everything"));
    expect(await screen.findByText(/批量删除将逐项确认/)).toBeTruthy();

    fireEvent.click(screen.getByText("删除并备份（2 项）"));

    await waitFor(() => expect(callsOf("registry_health_delete")).toHaveLength(1));
    expect(window.confirm).toHaveBeenCalledTimes(2);
    expect(String(vi.mocked(window.confirm).mock.calls[0][0])).toContain("1/2");
    expect(String(vi.mocked(window.confirm).mock.calls[1][0])).toContain("2/2");
    expect(callsOf("registry_health_delete")[0]).toEqual({
      targets: [
        {
          root: "HKCU",
          subkey: "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
          valueName: "GhostLauncher",
        },
      ],
    });
  });

  it("HKLM 项删除带上 HKLM 目标（后端走提权 exe 白名单）", async () => {
    mockInvoke({
      registry_health_scan: () =>
        Promise.resolve(ok({ ...REPORT, runItems: [RUN_HKLM_L2] })),
      registry_health_delete: () =>
        Promise.resolve(ok({ deleted: ["HklmApp"], failed: [], backups: ["C:\\bk\\hklm.reg"] })),
    });
    render(<RegistryHealth />);
    await screen.findByText("HklmApp");

    fireEvent.click(screen.getByLabelText("选择 HklmApp"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    await waitFor(() => expect(callsOf("registry_health_delete")).toHaveLength(1));
    expect(callsOf("registry_health_delete")[0]).toEqual({
      targets: [
        {
          root: "HKLM",
          subkey: "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
          valueName: "HklmApp",
        },
      ],
    });
  });

  it("提权被取消（2004）时明确报错，不显示已删除", async () => {
    mockInvoke({
      registry_health_scan: () =>
        Promise.resolve(ok({ ...REPORT, runItems: [RUN_HKLM_L2] })),
      registry_health_delete: () =>
        Promise.resolve({
          code: 2004,
          message: "需要管理员权限，提权被取消",
          data: null,
        }),
    });
    render(<RegistryHealth />);
    await screen.findByText("HklmApp");

    fireEvent.click(screen.getByLabelText("选择 HklmApp"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    expect(await screen.findByText("未能删除")).toBeTruthy();
    expect(screen.getByText(/提权被取消或失败/)).toBeTruthy();
    expect(screen.queryByText(/已删除/)).toBeNull();
  });

  it("备份失败（2006）时明确报错，不显示已删除", async () => {
    mockInvoke({
      registry_health_delete: () =>
        Promise.resolve({
          code: 2006,
          message: "注册表备份失败，删除已取消",
          data: null,
        }),
    });
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    expect(await screen.findByText("未能删除")).toBeTruthy();
    expect(screen.getByText(/fail-closed/)).toBeTruthy();
    expect(screen.queryByText(/已删除/)).toBeNull();
  });

  it("部分成功时不误导为全部成功，展示成功与失败数量", async () => {
    mockInvoke({
      registry_health_delete: () =>
        Promise.resolve(ok({
          deleted: ["GhostLauncher"],
          failed: [{ name: "HklmApp", reason: "用户取消了 UAC 提权请求" }],
          backups: ["C:\\bk\\1.reg", "C:\\bk\\2.reg"],
        })),
    });
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    expect(await screen.findByText("已删除 1 个，失败 1 个")).toBeTruthy();
    expect(screen.getByText(/用户取消了 UAC 提权请求/)).toBeTruthy();
  });
});

describe("issue #58：注册表删除的还原点确认与展示", () => {
  it("2007 时二次确认后带 skipRestorePoint 重试并如实标注未创建", async () => {
    let deleteCount = 0;
    mockInvoke({
      registry_health_delete: () => {
        deleteCount += 1;
        if (deleteCount === 1) {
          return Promise.resolve({
            code: 2007,
            message: "系统还原点创建失败",
            data: null,
          });
        }
        return Promise.resolve(
          ok({ deleted: ["GhostLauncher"], failed: [], backups: ["C:\\bk\\1.reg"] })
        );
      },
    });
    vi.mocked(window.confirm).mockReturnValue(true);
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    await waitFor(() => expect(callsOf("registry_health_delete")).toHaveLength(2));
    const calls = callsOf("registry_health_delete");
    expect(calls[0]).toEqual({
      targets: [
        {
          root: "HKCU",
          subkey: "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
          valueName: "GhostLauncher",
        },
      ],
    });
    expect(calls[1]).toEqual({
      targets: [
        {
          root: "HKCU",
          subkey: "Software\\Microsoft\\Windows\\CurrentVersion\\Run",
          valueName: "GhostLauncher",
        },
      ],
      skipRestorePoint: true,
    });
    expect(vi.mocked(window.confirm)).toHaveBeenCalledTimes(2);
    expect(String(vi.mocked(window.confirm).mock.calls[1][0])).toContain("系统还原点创建失败");
    expect(await screen.findByText(/本次未创建系统还原点/)).toBeTruthy();
  });

  it("取消还原点失败确认时不重试并提示已取消", async () => {
    mockInvoke({
      registry_health_delete: () =>
        Promise.resolve({ code: 2007, message: "系统还原点创建失败", data: null }),
    });
    vi.mocked(window.confirm)
      .mockReturnValueOnce(true)
      .mockReturnValueOnce(false);
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    expect(await screen.findByText(/已取消删除：系统还原点创建失败/)).toBeTruthy();
    expect(callsOf("registry_health_delete")).toHaveLength(1);
  });

  it("成功删除时展示还原点名称与序号", async () => {
    mockInvoke({
      registry_health_delete: () =>
        Promise.resolve(
          ok({
            deleted: ["GhostLauncher"],
            failed: [],
            backups: ["C:\\bk\\1.reg"],
            restorePointName: "C-clean cleanup #0 2026-12-25 00:00:00",
            restorePointSeq: 42,
          })
        ),
    });
    render(<RegistryHealth />);
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getByLabelText("选择 GhostLauncher"));
    fireEvent.click(screen.getByText("删除并备份（1 项）"));

    expect(await screen.findByText(/删除前已创建系统还原点/)).toBeTruthy();
    expect(screen.getByText(/C-clean cleanup #0 2026-12-25 00:00:00/)).toBeTruthy();
    expect(screen.getByText(/（#42）/)).toBeTruthy();
  });
});
