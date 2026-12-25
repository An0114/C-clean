// task-068：注册表健康中心（F 模块）——Run 键 / 卸载残留 / 计划任务三分类体检。
//
// 三条安全边界（和 task-067 一脉相承）：
//
// 1. **只有 Run 启动项可删**，且只删「值」不删键。卸载残留删了会影响
//    「应用和功能」的卸载/修复流程；计划任务删除风险更高——两者都只展示，
//    引导用户走各自的正规入口。
// 2. **L3 项没有勾选框**（系统组件 / 安全软件）。后端还会独立复核一次，
//    前端这道只是「别让用户白点」。
// 3. **删前必须备份**，且备份路径要显示给用户——不告诉用户备份在哪，
//    等于没备份。备份失败时后端不会删（fail-closed），UI 会看到失败原因。
//
// 颜色全走 CSS 变量，深色主题自动跟随。

import { useCallback, useEffect, useState } from "react";
import { api, apiRaw } from "../utils/invoke";
import { t } from "../i18n";

/** 与 engine RegistryHealthItem（camelCase）对齐。 */
interface RegistryHealthItem {
  name: string;
  path: string;
  category: string;
  riskLevel: string;
  recommendation: string;
  registryKey: string;
  valueName: string;
  exists: boolean;
  deletable: boolean;
}

/** 与 engine RegistryHealthReport（camelCase）对齐。 */
interface RegistryHealthReport {
  runItems: RegistryHealthItem[];
  uninstallItems: RegistryHealthItem[];
  taskItems: RegistryHealthItem[];
  taskScanAvailable: boolean;
  elapsedMs: number;
}

interface RunTarget {
  root: string;
  subkey: string;
  valueName: string;
}

interface RegistryDeleteFailure {
  name: string;
  reason: string;
}

interface RegistryDeleteResult {
  deleted: string[];
  failed: RegistryDeleteFailure[];
  backups: string[];
  /** issue #58：删除前成功创建的系统还原点名称；未创建 / 跳过时为 null。 */
  restorePointName?: string | null;
  /** issue #58：删除前成功创建的系统还原点序号；未创建 / 跳过时为 null。 */
  restorePointSeq?: number | null;
}

const RISK_L3 = "L3";

/** 安全红线拒绝（engine::ipc::error_codes::WHITELIST_DENIED）。 */
const CODE_WHITELIST_DENIED = 2002;
/** 提权被取消（engine::ipc::error_codes::ELEVATION_DENIED）。 */
const CODE_ELEVATION_DENIED = 2004;
/** 注册表备份失败（engine::ipc::error_codes::REG_BACKUP_FAILED）。 */
const CODE_REG_BACKUP_FAILED = 2006;
/** 系统还原点创建失败（engine::ipc::error_codes::RESTOREPOINT_FAILED）。 */
const CODE_RESTOREPOINT_FAILED = 2007;

type InnerTab = "run" | "uninstall" | "task";

const cardStyle: React.CSSProperties = {
  border: "1px solid var(--border)",
  borderRadius: 8,
  padding: "14px 16px",
  background: "var(--surface, var(--bg))",
};

const thStyle: React.CSSProperties = {
  padding: "8px 12px",
  fontWeight: 500,
  color: "var(--text-muted)",
  textAlign: "left",
  fontSize: 12,
};

const tdStyle: React.CSSProperties = {
  padding: "8px 12px",
  verticalAlign: "top",
};

/** 风险徽标：L3 红（禁删）/ L2 橙（需确认）。 */
function RiskBadge({ level }: { level: string }) {
  const isL3 = level === RISK_L3;
  return (
    <span
      style={{
        display: "inline-block",
        padding: "1px 6px",
        borderRadius: 4,
        fontSize: 11,
        background: isL3 ? "#fee2e2" : "#fef3c7",
        border: `1px solid ${isL3 ? "#fca5a5" : "#fcd34d"}`,
        color: isL3 ? "#b91c1c" : "#92400e",
        whiteSpace: "nowrap",
      }}
      title={isL3 ? "L3：本工具不代删（系统组件或安全软件）" : "L2：删除前需逐项确认"}
    >
      {isL3 ? "L3 禁删" : "L2 需确认"}
    </span>
  );
}

/** 「目标文件已不存在」提示——这是最值得清的一类，要显眼。 */
function MissingBadge() {
  return (
    <span
      style={{
        display: "inline-block",
        padding: "1px 6px",
        borderRadius: 4,
        fontSize: 11,
        background: "#fef2f2",
        border: "1px solid #fecaca",
        color: "#991b1b",
        whiteSpace: "nowrap",
      }}
      title="启动项指向的程序文件已不存在，大概率是卸载残留"
    >
      文件已不存在
    </span>
  );
}

/** 从 `HKCU\Software\...\Run` 拆出 (root, subkey)。 */
function toTarget(item: RegistryHealthItem): RunTarget | null {
  const key = item.registryKey;
  const i = key.indexOf("\\");
  if (i <= 0) return null;
  return {
    root: key.slice(0, i),
    subkey: key.slice(i + 1),
    valueName: item.valueName,
  };
}

/** 勾选键：不同 root/subkey 下可能有同名值，必须带上键路径。 */
function selectKey(item: RegistryHealthItem): string {
  return `${item.registryKey}|${item.valueName}`;
}

export default function RegistryHealth() {
  const [report, setReport] = useState<RegistryHealthReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");

  const [tab, setTab] = useState<InnerTab>("run");
  const [selected, setSelected] = useState<Set<string>>(new Set());

  const [deleting, setDeleting] = useState(false);
  const [delResult, setDelResult] = useState<RegistryDeleteResult | null>(null);
  const [delError, setDelError] = useState("");
  const [restorePointSkipped, setRestorePointSkipped] = useState(false);

  const scan = useCallback(async () => {
    setLoading(true);
    setError("");
    try {
      const r = await api<RegistryHealthReport>("registry_health_scan", {});
      setReport(r);
      setSelected(new Set());
    } catch (e) {
      setReport(null);
      setError(String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void scan();
  }, [scan]);

  const toggle = useCallback((key: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  }, []);

  const doDelete = useCallback(async () => {
    if (!report) return;
    // 从当前报告里按勾选键反查 item，避免把 UI 状态当数据源
    const picked = report.runItems.filter((i) => selected.has(selectKey(i)));
    if (picked.length === 0) return;

    // issue #56：默认逐项确认。批量删除也必须逐项确认，不能一次确认删多项。
    const targets: RunTarget[] = [];
    for (let idx = 0; idx < picked.length; idx += 1) {
      const i = picked[idx];
      const t = toTarget(i);
      if (!t) continue;
      const ok = window.confirm(
        `将删除启动项「${i.name}」（${idx + 1}/${picked.length}）\n\n` +
          `键：${i.registryKey}\n命令：${i.path}\n\n` +
          "删除前会自动导出 .reg 备份并写入历史记录；HKLM 项将单独请求管理员权限。" +
          "确认删除这一项？"
      );
      if (ok) targets.push(t);
    }
    if (targets.length === 0) return;

    setDeleting(true);
    setDelError("");
    setDelResult(null);
    setRestorePointSkipped(false);
    try {
      let env = await apiRaw<RegistryDeleteResult>("registry_health_delete", { targets });
      if (env.code === CODE_RESTOREPOINT_FAILED) {
        // issue #58：注册表 Run 删除前同样建还原点；失败必须二次确认，不能静默继续。
        const go = window.confirm(
          "系统还原点创建失败。\n\n" +
            "常见原因：系统还原功能未开启、UAC 提权被取消、或还原点磁盘空间不足。\n\n" +
            "删除注册表启动项前仍会导出 .reg 备份，但没有系统级回滚点。\n\n" +
            "是否继续删除？"
        );
        if (!go) {
          setDelError("已取消删除：系统还原点创建失败");
          return;
        }
        setRestorePointSkipped(true);
        env = await apiRaw<RegistryDeleteResult>("registry_health_delete", {
          targets,
          skipRestorePoint: true,
        });
      }
      if (env.code === CODE_WHITELIST_DENIED) {
        setDelError("全部被安全红线拒绝：勾选项里有系统组件或安全软件启动项（L3）");
        return;
      }
      if (env.code === CODE_ELEVATION_DENIED) {
        setDelError(
          "提权被取消或失败：HKLM 启动项未删除。可重试，并在 UAC 弹窗中选择「是」；HKCU 项不需要提权。"
        );
        return;
      }
      if (env.code === CODE_REG_BACKUP_FAILED) {
        setDelError("注册表备份写入失败，已中止删除（fail-closed）。请检查数据目录写入权限后重试。");
        return;
      }
      if (env.code !== 0) {
        setDelError(env.message);
        return;
      }
      setDelResult(env.data);
      await scan();
    } catch (e) {
      setDelError(String(e));
    } finally {
      setDeleting(false);
    }
  }, [report, selected, scan]);

  const runCount = report?.runItems.length ?? 0;
  const uninstallCount = report?.uninstallItems.length ?? 0;
  const taskCount = report?.taskItems.length ?? 0;
  const missingCount = report?.runItems.filter((i) => !i.exists).length ?? 0;

  return (
    <main
      style={{
        padding: 24,
        fontFamily: "system-ui, sans-serif",
        background: "var(--bg)",
        minHeight: "100vh",
        boxSizing: "border-box",
        color: "var(--text)",
      }}
    >
      <div
        style={{
          display: "flex",
          alignItems: "baseline",
          justifyContent: "space-between",
          flexWrap: "wrap",
          gap: 8,
        }}
      >
        <div>
          <h1 style={{ margin: "0 0 4px" }}>{t("page.registry")}</h1>
          <p style={{ color: "var(--text-muted)", margin: 0, fontSize: 13 }}>
            开机启动项 / 卸载残留 / 计划任务体检。
            <strong>只有启动项可以代删</strong>，且删前自动导出 .reg 备份。
          </p>
        </div>
        <button
          onClick={scan}
          disabled={loading || deleting}
          style={{
            padding: "8px 16px",
            fontSize: 13,
            borderRadius: 6,
            border: "1px solid var(--border)",
            background: "var(--bg)",
            color: "var(--text)",
            cursor: loading || deleting ? "not-allowed" : "pointer",
          }}
        >
          {loading ? "扫描中…" : "重新扫描"}
        </button>
      </div>

      {loading && (
        <div style={{ marginTop: 16, fontSize: 13, color: "var(--text-muted)" }}>
          正在读取注册表与计划任务…
        </div>
      )}

      {error && (
        <div
          style={{
            marginTop: 16,
            background: "#fee2e2",
            border: "1px solid #fca5a5",
            color: "#b91c1c",
            padding: 12,
            borderRadius: 8,
            fontSize: 13,
          }}
        >
          <div style={{ fontWeight: 600, marginBottom: 4 }}>扫描失败</div>
          <div style={{ wordBreak: "break-all" }}>{error}</div>
        </div>
      )}

      {report && (
        <>
          <div style={{ marginTop: 14, fontSize: 12, color: "var(--text-muted)" }}>
            耗时 {report.elapsedMs} ms
            {missingCount > 0 && (
              <span style={{ color: "#b45309" }}>
                {" "}
                · 其中 {missingCount} 个启动项指向的文件已不存在（疑似卸载残留）
              </span>
            )}
          </div>

          <div style={{ marginTop: 12, display: "flex", gap: 8 }}>
            <TabButton active={tab === "run"} onClick={() => setTab("run")}>
              启动项（{runCount}）
            </TabButton>
            <TabButton active={tab === "uninstall"} onClick={() => setTab("uninstall")}>
              卸载残留（{uninstallCount}）
            </TabButton>
            <TabButton active={tab === "task"} onClick={() => setTab("task")}>
              计划任务（{taskCount}）
            </TabButton>
          </div>

          {tab === "run" && (
            <RunTab items={report.runItems} selected={selected} onToggle={toggle} />
          )}
          {tab === "uninstall" && <ReadOnlyTab items={report.uninstallItems} kind="uninstall" />}
          {tab === "task" && (
            <ReadOnlyTab
              items={report.taskItems}
              kind="task"
              unavailableNote={
                report.taskScanAvailable
                  ? undefined
                  : "读取计划任务需要管理员权限（C:\\Windows\\System32\\Tasks 默认只有管理员可读）。" +
                    "以管理员身份运行本程序才能看到这一栏；本工具不代删计划任务，也可直接用「任务计划程序」查看。"
              }
            />
          )}

          {tab === "run" && selected.size > 0 && (
            <div
              style={{
                ...cardStyle,
                marginTop: 12,
                display: "flex",
                alignItems: "center",
                justifyContent: "space-between",
                gap: 12,
                flexWrap: "wrap",
              }}
            >
              <div style={{ fontSize: 13 }}>
                已选 <strong>{selected.size}</strong> 项
                {selected.size > 1 && (
                  <span style={{ color: "var(--text-muted)" }}>
                    {" "}· 批量删除将逐项确认，HKLM 项逐项请求 UAC
                  </span>
                )}
              </div>
              <button
                onClick={doDelete}
                disabled={deleting}
                style={{
                  padding: "8px 16px",
                  fontSize: 13,
                  borderRadius: 6,
                  border: "1px solid #b45309",
                  background: deleting ? "#fde68a" : "#f59e0b",
                  color: deleting ? "#92400e" : "#fff",
                  cursor: deleting ? "not-allowed" : "pointer",
                }}
              >
                {deleting ? "删除中…" : `删除并备份（${selected.size} 项）`}
              </button>
            </div>
          )}

          {delError && (
            <div
              style={{
                marginTop: 12,
                background: "#fee2e2",
                border: "1px solid #fca5a5",
                color: "#b91c1c",
                padding: 12,
                borderRadius: 8,
                fontSize: 13,
              }}
            >
              <div style={{ fontWeight: 600, marginBottom: 4 }}>未能删除</div>
              <div style={{ wordBreak: "break-all" }}>{delError}</div>
            </div>
          )}

          {delResult && (
            <div
              style={{
                marginTop: 12,
                background:
                  delResult.failed.length === 0
                    ? "#ecfdf5"
                    : delResult.deleted.length === 0
                      ? "#fee2e2"
                      : "#fffbeb",
                border: `1px solid ${
                  delResult.failed.length === 0
                    ? "#6ee7b7"
                    : delResult.deleted.length === 0
                      ? "#fca5a5"
                      : "#fcd34d"
                }`,
                color:
                  delResult.failed.length === 0
                    ? "#065f46"
                    : delResult.deleted.length === 0
                      ? "#b91c1c"
                      : "#92400e",
                padding: 12,
                borderRadius: 8,
                fontSize: 13,
              }}
            >
              <div style={{ fontWeight: 600, marginBottom: 4 }}>
                {delResult.deleted.length > 0 && delResult.failed.length === 0
                  ? `已删除 ${delResult.deleted.length} 个启动项`
                  : delResult.deleted.length > 0
                    ? `已删除 ${delResult.deleted.length} 个，失败 ${delResult.failed.length} 个`
                    : `删除未完成（${delResult.failed.length} 项失败）`}
              </div>
              {(delResult.restorePointName || delResult.restorePointSeq != null) && (
                <div style={{ marginTop: 4 }}>
                  删除前已创建系统还原点：
                  {delResult.restorePointName ? ` ${delResult.restorePointName}` : ""}
                  {delResult.restorePointSeq != null ? `（#${delResult.restorePointSeq}）` : ""}
                </div>
              )}
              {restorePointSkipped && (
                <div style={{ marginTop: 4 }}>
                  本次未创建系统还原点（已按您的确认继续删除）
                </div>
              )}
              {/* 备份路径必须显示：不告诉用户备份在哪，等于没备份 */}
              {delResult.backups.length > 0 && (
                <div style={{ marginTop: 4 }}>
                  <div style={{ fontWeight: 600 }}>备份文件（双击即可还原）：</div>
                  {delResult.backups.map((b) => (
                    <div
                      key={b}
                      style={{
                        fontFamily: "ui-monospace, SFMono-Regular, Consolas, monospace",
                        fontSize: 11,
                        wordBreak: "break-all",
                        marginTop: 2,
                      }}
                    >
                      {b}
                    </div>
                  ))}
                </div>
              )}
              {delResult.failed.length > 0 && (
                <div style={{ marginTop: 6 }}>
                  <div style={{ fontWeight: 600 }}>失败 {delResult.failed.length} 项：</div>
                  {delResult.failed.map((f) => (
                    <div key={f.name} style={{ wordBreak: "break-all", marginTop: 2 }}>
                      {f.name} — {f.reason}
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}
        </>
      )}
    </main>
  );
}

function TabButton({
  active,
  onClick,
  children,
}: {
  active: boolean;
  onClick: () => void;
  children: React.ReactNode;
}) {
  return (
    <button
      onClick={onClick}
      style={{
        padding: "7px 14px",
        fontSize: 13,
        borderRadius: 6,
        border: `1px solid ${active ? "#2563eb" : "var(--border)"}`,
        background: active ? "#2563eb" : "var(--bg)",
        color: active ? "#fff" : "var(--text)",
        cursor: "pointer",
      }}
    >
      {children}
    </button>
  );
}

/** 启动项：可勾选（L3 除外）→ 删除并备份。 */
function RunTab({
  items,
  selected,
  onToggle,
}: {
  items: RegistryHealthItem[];
  selected: Set<string>;
  onToggle: (key: string) => void;
}) {
  if (items.length === 0) {
    return (
      <div style={{ ...cardStyle, marginTop: 12, fontSize: 13, color: "var(--text-muted)" }}>
        没有开机启动项。
      </div>
    );
  }
  return (
    <Table
      head={
        <>
          <th style={{ ...thStyle, width: 36 }}>选</th>
          {/* task-082：**每一列都要定宽**。
              表格是 `table-layout: auto`，只要有一列没给宽度，浏览器就按内容撑——
              名称（`doubaowork`）和建议（一整句话）会把总宽顶出容器，右侧两列默认看不见；
              反过来只给部分列定宽，没定宽的那列又会被挤成每行 4 个字。
              36 + 140 + 260 + 100 + 220 ≈ 756，在 771 的容器里刚好放下。 */}
          <th style={{ ...thStyle, width: 140 }}>名称</th>
          <th style={{ ...thStyle, width: 260 }}>命令</th>
          <th style={{ ...thStyle, width: 100 }}>风险</th>
          <th style={{ ...thStyle, width: 220 }}>建议</th>
        </>
      }
    >
      {items.map((i) => {
        const key = selectKey(i);
        return (
          <tr key={key} style={{ borderTop: "1px solid var(--border)" }}>
            <td style={tdStyle}>
              {/* L3 禁删：不给勾选框，从交互上就断掉 */}
              {i.deletable ? (
                <input
                  type="checkbox"
                  aria-label={`选择 ${i.name}`}
                  checked={selected.has(key)}
                  onChange={() => onToggle(key)}
                />
              ) : (
                <span title="L3 禁删" style={{ color: "var(--text-muted)", fontSize: 11 }}>
                  —
                </span>
              )}
            </td>
            <td
              style={{ ...tdStyle, fontWeight: 500, wordBreak: "break-word" }}
              title={i.registryKey}
            >
              {i.name}
              {!i.exists && (
                <div style={{ marginTop: 3 }}>
                  <MissingBadge />
                </div>
              )}
            </td>
            {/* task-082：命令列横向滚动。
                **必须包一层 div**——`overflow-x` 写在 `<td>` 上是不生效的
                （CSS 规范里 table-cell 的 overflow 会作用到整个表格）。
                原来的 `wordBreak: "break-all"` 会把长命令折成多行，与「横向滚动」
                二选一；这里改成 `nowrap + 滚动`，一行内左右拖动更符合看命令行的习惯。
                title 原来挂的是 `registryKey`（hover 命令列却看到注册表键，答非所问），
                改挂 `i.path` 完整命令；键挪到「名称」列，信息没丢。 */}
            <td style={tdStyle} title={i.path}>
              <div
                style={{
                  maxWidth: 300,
                  overflowX: "auto",
                  whiteSpace: "nowrap",
                  fontFamily: "ui-monospace, SFMono-Regular, Consolas, monospace",
                  fontSize: 11,
                  // 滚动条跟随主题：`scrollbar-color` 是标准属性（Chromium 121+ 支持），
                  // 比 `::-webkit-scrollbar` 好在能写进 inline style——本项目没有样式表。
                  // 深色下用 `--border` 当滑块色，不会出现一条刺眼的白条。
                  scrollbarWidth: "thin",
                  scrollbarColor: "var(--border) transparent",
                } as React.CSSProperties}
              >
                {i.path}
              </div>
            </td>
            <td style={tdStyle}>
              <RiskBadge level={i.riskLevel} />
            </td>
            <td
              style={{
                ...tdStyle,
                color: "var(--text-muted)",
                lineHeight: 1.6,
                wordBreak: "break-word",
              }}
            >
              {i.recommendation}
            </td>
          </tr>
        );
      })}
    </Table>
  );
}

/** 卸载残留 / 计划任务：只读，没有勾选框也没有删除按钮。 */
function ReadOnlyTab({
  items,
  kind,
  unavailableNote,
}: {
  items: RegistryHealthItem[];
  kind: "uninstall" | "task";
  unavailableNote?: string;
}) {
  if (unavailableNote) {
    return (
      <div
        style={{
          ...cardStyle,
          marginTop: 12,
          background: "#fffbeb",
          border: "1px solid #fcd34d",
          color: "#92400e",
          fontSize: 13,
          lineHeight: 1.7,
        }}
      >
        {unavailableNote}
      </div>
    );
  }
  if (items.length === 0) {
    return (
      <div style={{ ...cardStyle, marginTop: 12, fontSize: 13, color: "var(--text-muted)" }}>
        {kind === "uninstall" ? "没有发现卸载残留。" : "没有发现计划任务。"}
      </div>
    );
  }

  return (
    // task-082：原来 `overflow: hidden` 会把超出容器宽度的列**直接裁掉**——
    // 命令列改成「固定 300px + 不折行」后，表格总宽更容易超出，右侧的
    // 「风险」「建议」就整列看不见且滚不到。改成 `overflowX: auto`：
    // 超宽时整表可横向拖动，列一个都不会丢。
    <div style={{ ...cardStyle, marginTop: 12, padding: 0, overflowX: "auto" }}>
      <div
        style={{
          padding: "12px 16px",
          borderBottom: "1px solid var(--border)",
          background: "#eff6ff",
          color: "#1e40af",
          fontSize: 12,
          lineHeight: 1.7,
        }}
      >
        {kind === "uninstall" ? (
          <>
            注册表里有卸载项，但它记录的安装目录已不存在。
            <strong>本工具不代删注册表键</strong>——删了会影响「应用和功能」的卸载/修复流程。
          </>
        ) : (
          <>
            计划任务列表。
            <strong>本工具不代删计划任务</strong>——任务可能是系统组件，删错影响面比启动项大得多。
          </>
        )}
      </div>
      <table style={{ width: "100%", borderCollapse: "collapse", fontSize: 12 }}>
        <thead>
          <tr>
            {/* task-082：同 RunTable——每一列都定宽，否则长内容会把总宽顶出容器。 */}
            <th style={{ ...thStyle, width: 150 }}>名称</th>
            <th style={{ ...thStyle, width: 260 }}>路径</th>
            <th style={{ ...thStyle, width: 100 }}>风险</th>
            <th style={{ ...thStyle, width: 220 }}>建议</th>
          </tr>
        </thead>
        <tbody>
          {items.map((i) => (
            <tr key={`${i.registryKey}|${i.name}`} style={{ borderTop: "1px solid var(--border)" }}>
              <td style={{ ...tdStyle, fontWeight: 500 }}>
                {i.name}
                {!i.exists && kind === "task" && (
                  <div style={{ marginTop: 3 }}>
                    <MissingBadge />
                  </div>
                )}
              </td>
              <td style={{ ...tdStyle, wordBreak: "break-all", fontSize: 11 }} title={i.registryKey}>
                {i.path}
              </td>
              <td style={tdStyle}>
                <RiskBadge level={i.riskLevel} />
              </td>
              <td
              style={{
                ...tdStyle,
                color: "var(--text-muted)",
                lineHeight: 1.6,
                wordBreak: "break-word",
              }}
            >
                {i.recommendation}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function Table({ head, children }: { head: React.ReactNode; children: React.ReactNode }) {
  return (
    // task-082：原来 `overflow: hidden` 会把超出容器宽度的列**直接裁掉**——
    // 命令列改成「固定 300px + 不折行」后，表格总宽更容易超出，右侧的
    // 「风险」「建议」就整列看不见且滚不到。改成 `overflowX: auto`：
    // 超宽时整表可横向拖动，列一个都不会丢。
    <div style={{ ...cardStyle, marginTop: 12, padding: 0, overflowX: "auto" }}>
      <table style={{ width: "100%", borderCollapse: "collapse", fontSize: 12 }}>
        <thead>
          <tr>{head}</tr>
        </thead>
        <tbody>{children}</tbody>
      </table>
    </div>
  );
}
