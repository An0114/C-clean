// task-027 / issue #56：历史明细页。
// 审计日志：invoke('audit_log_list', { sessionId, limit, offset })，分页展示。
// 注册表备份：invoke('registry_backup_list') 查看 .reg 备份，导出时调 registry_backup_export。

import { Fragment, useCallback, useEffect, useState } from "react";
import { formatTs } from "../utils/formatTimestamp";
import { api } from "../utils/invoke";
import { t } from "../i18n";

// engine AuditLogEntry 是 #[serde(rename_all = "camelCase")]，前端用 camelCase。
interface AuditLogEntry {
  id: number;
  sessionId: number | null;
  eventType: string;
  path: string;
  detail: string | null;
  createdAt: number;
}

interface ScanSessionOption {
  id: number;
  startedAt: number;
  status: string;
}

/** 与 engine RegistryBackupEntry（camelCase）对齐。 */
interface RegistryBackupEntry {
  id: number;
  taskId: number | null;
  regPath: string;
  valueName: string;
  valueData: string;
  exportFilePath: string;
  createdAt: number;
  result: string;
  fileExists: boolean;
  contentPreview: string | null;
}

/** 与 engine RegistryBackupExport（camelCase）对齐。 */
interface RegistryBackupExport {
  exported: boolean;
  path: string | null;
  message: string;
}

type Status = "loading" | "ok" | "error";
type BackupStatus = "idle" | Status;
type HistoryTab = "audit" | "backup";

const PAGE_SIZE = 20;
const BACKUP_LIMIT = 200;

const BACKUP_RESULT_LABEL: Record<string, string> = {
  success: "删除成功",
  pending: "处理中",
  failed: "删除失败",
  elevation_cancelled: "提权已取消",
  elevation_failed: "提权失败",
};

const thStyle: React.CSSProperties = {
  textAlign: "left",
  padding: "8px 12px",
  borderBottom: "1px solid var(--border)",
  fontSize: 12,
  color: "var(--text-muted)",
  fontWeight: 600,
  background: "var(--bg)",
};

const tdStyle: React.CSSProperties = {
  padding: "8px 12px",
  borderBottom: "1px solid var(--border)",
  fontSize: 13,
  color: "var(--text)",
  verticalAlign: "top",
};

const monoStyle: React.CSSProperties = {
  fontFamily: "ui-monospace, SFMono-Regular, Consolas, monospace",
  fontSize: 11,
  wordBreak: "break-all",
};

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

export default function History() {
  const [tab, setTab] = useState<HistoryTab>("audit");

  // 审计日志
  const [status, setStatus] = useState<Status>("loading");
  const [rows, setRows] = useState<AuditLogEntry[]>([]);
  const [offset, setOffset] = useState(0);
  const [msg, setMsg] = useState<string>("");
  const [sessionId, setSessionId] = useState<number | null>(null);
  const [sessions, setSessions] = useState<ScanSessionOption[]>([]);

  // 注册表备份
  const [backupStatus, setBackupStatus] = useState<BackupStatus>("idle");
  const [backups, setBackups] = useState<RegistryBackupEntry[]>([]);
  const [backupMsg, setBackupMsg] = useState<string>("");
  const [previewId, setPreviewId] = useState<number | null>(null);
  const [exportingId, setExportingId] = useState<number | null>(null);
  const [exportResult, setExportResult] = useState<
    (RegistryBackupExport & { id: number }) | null
  >(null);

  const load = useCallback(async (off: number) => {
    setStatus("loading");
    setMsg("");
    try {
      const r = await api<AuditLogEntry[]>("audit_log_list", {
        sessionId,
        limit: PAGE_SIZE,
        offset: off,
      });
      setRows(r);
      setOffset(off);
      setStatus("ok");
    } catch (e) {
      setRows([]);
      setMsg(String(e));
      setStatus("error");
    }
  }, [sessionId]);

  const loadBackups = useCallback(async () => {
    setBackupStatus("loading");
    setBackupMsg("");
    setExportResult(null);
    try {
      const r = await api<RegistryBackupEntry[]>("registry_backup_list", {
        limit: BACKUP_LIMIT,
      });
      setBackups(r);
      setPreviewId(null);
      setBackupStatus("ok");
    } catch (e) {
      setBackups([]);
      setBackupMsg(String(e));
      setBackupStatus("error");
    }
  }, []);

  const doExport = useCallback(async (id: number) => {
    setExportingId(id);
    setExportResult(null);
    try {
      const r = await api<RegistryBackupExport>("registry_backup_export", { id });
      setExportResult({ id, ...r });
    } catch (e) {
      setExportResult({ id, exported: false, path: null, message: String(e) });
    } finally {
      setExportingId(null);
    }
  }, []);

  useEffect(() => {
    load(0);
  }, [load]);

  useEffect(() => {
    api<ScanSessionOption[]>("scan_session_list", {})
      .then(setSessions)
      .catch(() => setSessions([])); // 筛选选项加载失败不阻断历史列表
  }, []);

  // 备份页首次打开时懒加载，避免影响审计日志的既有行为。
  useEffect(() => {
    if (tab === "backup" && backupStatus === "idle") {
      void loadBackups();
    }
  }, [tab, backupStatus, loadBackups]);

  const canPrev = offset > 0;
  const canNext = rows.length === PAGE_SIZE; // 下一页可能还有

  return (
    <div>
      <h2 style={{ margin: "0 0 12px", fontSize: 18 }}>{t("page.history")}</h2>

      <div style={{ display: "flex", gap: 8, marginBottom: 14 }}>
        <TabButton active={tab === "audit"} onClick={() => setTab("audit")}>
          审计日志
        </TabButton>
        <TabButton active={tab === "backup"} onClick={() => setTab("backup")}>
          注册表备份
        </TabButton>
      </div>

      {tab === "audit" && (
        <>
          <label style={{ display: "flex", gap: 8, alignItems: "center", marginBottom: 12, fontSize: 13 }}>
            按扫描会话筛选
            <select
              data-testid="session-filter"
              value={sessionId ?? ""}
              onChange={(e) => {
                setOffset(0);
                setSessionId(e.target.value === "" ? null : Number(e.target.value));
              }}
              style={{ padding: "6px 8px", background: "var(--surface)", color: "var(--text)", border: "1px solid var(--border)", borderRadius: 6 }}
            >
              <option value="">全部会话</option>
              {sessions.map((s) => (
                <option key={s.id} value={s.id}>
                  #{s.id} · {formatTs(s.startedAt)} · {s.status}
                </option>
              ))}
            </select>
          </label>

          {status === "loading" && (
            <div style={{ opacity: 0.5, padding: 12 }}>
              {[0, 1, 2, 3].map((i) => (
                <div key={i} style={{ background: "var(--border)", height: 16, marginBottom: 8, borderRadius: 4 }} />
              ))}
            </div>
          )}

          {status === "error" && (
            <div
              style={{
                background: "rgba(220, 38, 38, 0.16)",
                border: "1px solid rgba(220, 38, 38, 0.45)",
                color: "#ef4444",
                padding: 12,
                borderRadius: 8,
              }}
            >
              <div style={{ fontWeight: 600, marginBottom: 4 }}>加载历史失败</div>
              <div style={{ fontSize: 13, marginBottom: 8 }}>{msg}</div>
              <button onClick={() => load(offset)}>重试</button>
            </div>
          )}

          {status === "ok" && (
            <>
              <table style={{ width: "100%", borderCollapse: "collapse", background: "var(--surface)", border: "1px solid var(--border)", borderRadius: 8 }}>
                <thead>
                  <tr>
                    <th style={thStyle}>时间</th>
                    <th style={thStyle}>事件类型</th>
                    <th style={thStyle}>路径</th>
                    <th style={thStyle}>详情</th>
                  </tr>
                </thead>
                <tbody>
                  {rows.length === 0 && (
                    <tr>
                      <td colSpan={4} style={{ ...tdStyle, textAlign: "center", color: "var(--text-muted)", padding: 24 }}>
                        暂无记录
                      </td>
                    </tr>
                  )}
                  {rows.map((r) => (
                    <tr key={r.id}>
                      <td style={{ ...tdStyle, whiteSpace: "nowrap" }}>{formatTs(r.createdAt)}</td>
                      <td style={{ ...tdStyle, whiteSpace: "nowrap" }}>{r.eventType}</td>
                      <td style={{ ...tdStyle, maxWidth: 360, wordBreak: "break-all" }}>{r.path}</td>
                      <td style={{ ...tdStyle, maxWidth: 320, wordBreak: "break-all", color: "var(--text-muted)" }}>
                        {r.detail ?? "-"}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>

              <div style={{ marginTop: 12, display: "flex", gap: 8, alignItems: "center" }}>
                <button disabled={!canPrev} onClick={() => load(Math.max(0, offset - PAGE_SIZE))}>
                  上一页
                </button>
                <span style={{ fontSize: 12, color: "var(--text-muted)" }}>
                  第 {offset + 1}–{offset + rows.length} 条
                </span>
                <button disabled={!canNext} onClick={() => load(offset + PAGE_SIZE)}>
                  下一页
                </button>
              </div>
            </>
          )}
        </>
      )}

      {tab === "backup" && (
        <>
          <div style={{ display: "flex", gap: 8, alignItems: "center", flexWrap: "wrap", marginBottom: 12 }}>
            <button onClick={() => void loadBackups()} disabled={backupStatus === "loading"}>
              {backupStatus === "loading" ? "加载中…" : "刷新备份"}
            </button>
            <span style={{ fontSize: 12, color: "var(--text-muted)" }}>
              删除启动项前自动导出的 .reg 备份；原文件缺失时仍保留历史记录。
            </span>
          </div>

          {backupStatus === "loading" && (
            <div style={{ opacity: 0.5, padding: 12 }}>
              {[0, 1, 2].map((i) => (
                <div key={i} style={{ background: "var(--border)", height: 16, marginBottom: 8, borderRadius: 4 }} />
              ))}
            </div>
          )}

          {backupStatus === "error" && (
            <div
              style={{
                background: "rgba(220, 38, 38, 0.16)",
                border: "1px solid rgba(220, 38, 38, 0.45)",
                color: "#ef4444",
                padding: 12,
                borderRadius: 8,
              }}
            >
              <div style={{ fontWeight: 600, marginBottom: 4 }}>加载注册表备份失败</div>
              <div style={{ fontSize: 13, marginBottom: 8, wordBreak: "break-all" }}>{backupMsg}</div>
              <button onClick={() => void loadBackups()}>重试</button>
            </div>
          )}

          {exportResult && (
            <div
              data-testid="backup-export-result"
              style={{
                marginBottom: 12,
                padding: 10,
                borderRadius: 8,
                fontSize: 13,
                background: exportResult.exported ? "#ecfdf5" : "#fffbeb",
                border: `1px solid ${exportResult.exported ? "#6ee7b7" : "#fcd34d"}`,
                color: exportResult.exported ? "#065f46" : "#92400e",
              }}
            >
              <div style={{ fontWeight: 600, marginBottom: 2 }}>
                {exportResult.exported ? "导出成功" : "未导出"}
              </div>
              <div style={{ wordBreak: "break-all" }}>{exportResult.message}</div>
              {exportResult.path && <div style={{ ...monoStyle, marginTop: 4 }}>{exportResult.path}</div>}
            </div>
          )}

          {backupStatus === "ok" && (
            <table style={{ width: "100%", borderCollapse: "collapse", background: "var(--surface)", border: "1px solid var(--border)", borderRadius: 8 }}>
              <thead>
                <tr>
                  <th style={thStyle}>时间</th>
                  <th style={thStyle}>键路径</th>
                  <th style={thStyle}>值名</th>
                  <th style={thStyle}>值数据</th>
                  <th style={thStyle}>备份文件</th>
                  <th style={thStyle}>结果</th>
                  <th style={thStyle}>操作</th>
                </tr>
              </thead>
              <tbody>
                {backups.length === 0 && (
                  <tr>
                    <td colSpan={7} style={{ ...tdStyle, textAlign: "center", color: "var(--text-muted)", padding: 24 }}>
                      暂无注册表备份（删除启动项前会自动在此记录）
                    </td>
                  </tr>
                )}
                {backups.map((b) => (
                  <Fragment key={b.id}>
                    <tr>
                      <td style={{ ...tdStyle, whiteSpace: "nowrap" }}>{formatTs(b.createdAt)}</td>
                      <td style={{ ...tdStyle, maxWidth: 240, wordBreak: "break-all" }}>{b.regPath}</td>
                      <td style={{ ...tdStyle, maxWidth: 160, wordBreak: "break-all" }}>{b.valueName}</td>
                      <td style={{ ...tdStyle, maxWidth: 220, wordBreak: "break-all", color: "var(--text-muted)" }}>
                        {b.valueData || "-"}
                      </td>
                      <td style={{ ...tdStyle, maxWidth: 260, wordBreak: "break-all" }}>
                        {b.fileExists ? (
                          <span style={monoStyle}>{b.exportFilePath}</span>
                        ) : (
                          <>
                            <div data-testid={`backup-missing-${b.id}`} style={{ color: "#b45309", fontWeight: 600 }}>
                              备份文件已不存在
                            </div>
                            <span style={{ ...monoStyle, color: "var(--text-muted)" }}>{b.exportFilePath}</span>
                          </>
                        )}
                      </td>
                      <td style={{ ...tdStyle, whiteSpace: "nowrap" }}>
                        {BACKUP_RESULT_LABEL[b.result] ?? b.result}
                      </td>
                      <td style={tdStyle}>
                        <div style={{ display: "flex", gap: 6, flexWrap: "wrap" }}>
                          <button
                            onClick={() => setPreviewId((prev) => (prev === b.id ? null : b.id))}
                          >
                            {previewId === b.id ? "收起" : "查看"}
                          </button>
                          <button
                            disabled={exportingId === b.id}
                            onClick={() => void doExport(b.id)}
                          >
                            {exportingId === b.id ? "导出中…" : "导出"}
                          </button>
                        </div>
                        {!b.fileExists && (
                          <div style={{ marginTop: 4, fontSize: 11, color: "#b45309" }}>
                            备份文件缺失，无法预览或恢复。
                          </div>
                        )}
                      </td>
                    </tr>
                    {previewId === b.id && (
                      <tr>
                        <td colSpan={7} style={{ ...tdStyle, background: "var(--bg)" }}>
                          {b.contentPreview != null ? (
                            <pre
                              data-testid="backup-preview"
                              style={{
                                margin: 0,
                                maxHeight: 260,
                                overflow: "auto",
                                fontFamily: "ui-monospace, SFMono-Regular, Consolas, monospace",
                                fontSize: 11,
                                whiteSpace: "pre-wrap",
                                wordBreak: "break-all",
                              }}
                            >
                              {b.contentPreview}
                            </pre>
                          ) : (
                            <div data-testid="backup-preview-missing" style={{ color: "#b45309" }}>
                              {b.fileExists
                                ? "备份文件无法读取，暂时无法预览"
                                : "备份文件已不存在（可能已被移动或删除），无法预览"}
                            </div>
                          )}
                        </td>
                      </tr>
                    )}
                  </Fragment>
                ))}
              </tbody>
            </table>
          )}
        </>
      )}
    </div>
  );
}
