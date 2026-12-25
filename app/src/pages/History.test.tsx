import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";
import History from "./History";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const mockedInvoke = vi.mocked(invoke);
const ok = (data: unknown) => ({ code: 0, message: "ok", data });

const sessions = [
  { id: 2, startedAt: 2000, status: "finished" },
  { id: 1, startedAt: 1000, status: "finished" },
];

const backups = [
  {
    id: 1,
    taskId: null,
    regPath: "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
    valueName: "GhostLauncher",
    valueData: "D:\\OldGame\\launcher.exe",
    exportFilePath: "C:\\Users\\An\\AppData\\Roaming\\com.and0114.cclean\\registry_backups\\backup-1.reg",
    createdAt: 1000,
    result: "success",
    fileExists: true,
    contentPreview:
      "Windows Registry Editor Version 5.00\r\n\r\n[HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run]\r\n\"GhostLauncher\"=\"D:\\\\OldGame\\\\launcher.exe\"",
  },
  {
    id: 2,
    taskId: null,
    regPath: "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\Run",
    valueName: "GoneApp",
    valueData: "C:\\Gone\\gone.exe",
    exportFilePath: "C:\\Users\\An\\AppData\\Roaming\\com.and0114.cclean\\registry_backups\\backup-2.reg",
    createdAt: 900,
    result: "elevation_cancelled",
    fileExists: false,
    contentPreview: null,
  },
];

beforeEach(() => {
  mockedInvoke.mockReset();
  mockedInvoke.mockImplementation(((cmd: string) => {
    if (cmd === "scan_session_list") return Promise.resolve(ok(sessions));
    if (cmd === "audit_log_list") {
      return Promise.resolve(ok([
        { id: 1, sessionId: 1, eventType: "permanent_delete", path: "C:\\Temp\\a.tmp", detail: null, createdAt: 1000 },
      ]));
    }
    if (cmd === "registry_backup_list") return Promise.resolve(ok(backups));
    if (cmd === "registry_backup_export") {
      return Promise.resolve(ok({
        exported: true,
        path: "C:\\Users\\An\\AppData\\Roaming\\com.and0114.cclean\\registry_exports\\registry-backup-1-1000.reg",
        message:
          "已导出到 C:\\Users\\An\\AppData\\Roaming\\com.and0114.cclean\\registry_exports\\registry-backup-1-1000.reg",
      }));
    }
    return Promise.resolve(ok(null));
  }) as unknown as typeof invoke);
});

afterEach(cleanup);

describe("History 会话筛选", () => {
  it("加载扫描会话下拉并默认查询全部会话", async () => {
    render(<History />);
    expect(await screen.findByTestId("session-filter")).toBeTruthy();
    expect(screen.getByText(/#2 ·/)).toBeTruthy();
    await waitFor(() => expect(mockedInvoke).toHaveBeenCalledWith("audit_log_list", {
      sessionId: null,
      limit: 20,
      offset: 0,
    }));
  });

  it("选择会话后从第一页按 sessionId 重新查询", async () => {
    render(<History />);
    const select = await screen.findByTestId("session-filter");
    fireEvent.change(select, { target: { value: "2" } });
    await waitFor(() => expect(mockedInvoke).toHaveBeenCalledWith("audit_log_list", {
      sessionId: 2,
      limit: 20,
      offset: 0,
    }));
  });
});

describe("History 注册表备份", () => {
  it("默认仍显示审计日志；切到注册表备份页才加载并展示备份字段", async () => {
    render(<History />);
    await screen.findByTestId("session-filter");
    expect(
      mockedInvoke.mock.calls.some(([c]) => c === "registry_backup_list")
    ).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "注册表备份" }));

    await waitFor(() =>
      expect(mockedInvoke).toHaveBeenCalledWith("registry_backup_list", { limit: 200 })
    );
    expect(await screen.findByText("GhostLauncher")).toBeTruthy();
    expect(screen.getByText("GoneApp")).toBeTruthy();
    expect(screen.getByText("D:\\OldGame\\launcher.exe")).toBeTruthy();
    expect(screen.getByText("删除成功")).toBeTruthy();
    expect(screen.getByText("提权已取消")).toBeTruthy();
    // 原文件缺失时给出明确提示
    expect(screen.getByTestId("backup-missing-2")).toBeTruthy();
  });

  it("可查看 .reg 备份内容预览", async () => {
    render(<History />);
    fireEvent.click(await screen.findByRole("button", { name: "注册表备份" }));
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getAllByRole("button", { name: "查看" })[0]);

    const preview = await screen.findByTestId("backup-preview");
    expect(preview.textContent).toContain("Windows Registry Editor Version 5.00");
    expect(preview.textContent).toContain("GhostLauncher");
  });

  it("缺失文件的预览优雅提示，不崩溃", async () => {
    render(<History />);
    fireEvent.click(await screen.findByRole("button", { name: "注册表备份" }));
    await screen.findByText("GoneApp");

    fireEvent.click(screen.getAllByRole("button", { name: "查看" })[1]);

    const missing = await screen.findByTestId("backup-preview-missing");
    expect(missing.textContent).toContain("备份文件已不存在");
  });

  it("导出成功时调用 export 并展示导出路径", async () => {
    render(<History />);
    fireEvent.click(await screen.findByRole("button", { name: "注册表备份" }));
    await screen.findByText("GhostLauncher");

    fireEvent.click(screen.getAllByRole("button", { name: "导出" })[0]);

    await waitFor(() =>
      expect(mockedInvoke).toHaveBeenCalledWith("registry_backup_export", { id: 1 })
    );
    const banner = await screen.findByTestId("backup-export-result");
    expect(banner.textContent).toContain("导出成功");
    expect(banner.textContent).toContain("registry_exports");
  });

  it("缺失文件导出时展示后端提示（未导出）", async () => {
    mockedInvoke.mockImplementation(((cmd: string) => {
      if (cmd === "scan_session_list") return Promise.resolve(ok(sessions));
      if (cmd === "audit_log_list") return Promise.resolve(ok([]));
      if (cmd === "registry_backup_list") return Promise.resolve(ok(backups));
      if (cmd === "registry_backup_export") {
        return Promise.resolve(ok({
          exported: false,
          path: null,
          message: "备份文件已不存在，可能已被移动或删除",
        }));
      }
      return Promise.resolve(ok(null));
    }) as unknown as typeof invoke);

    render(<History />);
    fireEvent.click(await screen.findByRole("button", { name: "注册表备份" }));
    await screen.findByText("GoneApp");

    fireEvent.click(screen.getAllByRole("button", { name: "导出" })[1]);

    await waitFor(() =>
      expect(mockedInvoke).toHaveBeenCalledWith("registry_backup_export", { id: 2 })
    );
    const banner = await screen.findByTestId("backup-export-result");
    expect(banner.textContent).toContain("未导出");
    expect(banner.textContent).toContain("备份文件已不存在");
  });

  it("备份列表加载失败时展示错误并可重试", async () => {
    let attempts = 0;
    mockedInvoke.mockImplementation(((cmd: string) => {
      if (cmd === "scan_session_list") return Promise.resolve(ok(sessions));
      if (cmd === "audit_log_list") return Promise.resolve(ok([]));
      if (cmd === "registry_backup_list") {
        attempts += 1;
        if (attempts === 1) return Promise.reject("数据库读取失败");
        return Promise.resolve(ok(backups));
      }
      return Promise.resolve(ok(null));
    }) as unknown as typeof invoke);

    render(<History />);
    fireEvent.click(await screen.findByRole("button", { name: "注册表备份" }));

    expect(await screen.findByText("加载注册表备份失败")).toBeTruthy();
    expect(screen.getByText(/数据库读取失败/)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "重试" }));
    expect(await screen.findByText("GhostLauncher")).toBeTruthy();
  });
});
