import { useEffect, useMemo, useRef, useState } from "react";
import type { Bridge, CloseAction, DimLevel, MessageDto } from "./bridge";
import { createRuntimeBridge } from "./bridge";
import {
  CLOSE_ACTIONS,
  DIM_OPTIONS,
  WALLPAPER_PRESETS,
  describeConnection,
  describeOffline,
  findWallpaperPreset,
  isSafeWallpaperUrl,
} from "./domain/status";
import {
  avatarColor,
  avatarInitial,
  countUnicodeScalars,
  formatDateHeader,
  formatListTime,
  formatMessageTime,
  formatUnreadBadge,
  messageStatusLabel,
  truncateId,
} from "./domain/format";
import { useMailbox } from "./state/useMailbox";

interface AppProps {
  bridge?: Bridge;
}

function dayKey(value: string): string {
  const date = new Date(value);
  return `${date.getFullYear()}-${date.getMonth()}-${date.getDate()}`;
}

const FOCUSABLE_SELECTOR =
  'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

function getFocusableElements(container: HTMLElement): HTMLElement[] {
  return Array.from(
    container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR),
  ).filter(
    (el) =>
      !el.hidden &&
      el.getAttribute("aria-hidden") !== "true" &&
      !el.closest("[hidden]"),
  );
}

function canFocus(el: HTMLElement | null): el is HTMLElement {
  return Boolean(
    el && el.isConnected && (el as { disabled?: boolean }).disabled !== true,
  );
}

function useModalDialog(
  dialogRef: { readonly current: HTMLDivElement | null },
  open: boolean,
  blocked: boolean,
  busy: boolean,
  onDismiss: () => void,
  invokerRef?: { current: HTMLElement | null },
  fallbackFocusRef?: { readonly current: HTMLElement | null },
) {
  const wasOpenRef = useRef(false);
  const previousFocusRef = useRef<HTMLElement | null>(null);
  const busyRef = useRef(busy);
  const onDismissRef = useRef(onDismiss);

  useEffect(() => {
    busyRef.current = busy;
    onDismissRef.current = onDismiss;
  }, [busy, onDismiss]);

  useEffect(() => {
    if (open && !wasOpenRef.current) {
      wasOpenRef.current = true;
      const dialog = dialogRef.current;
      const active =
        document.activeElement instanceof HTMLElement
          ? document.activeElement
          : null;
      previousFocusRef.current =
        invokerRef?.current ??
        (active && active !== document.body && !dialog?.contains(active)
          ? active
          : null);
      if (dialog) (getFocusableElements(dialog)[0] ?? dialog).focus();
    } else if (!open && wasOpenRef.current) {
      wasOpenRef.current = false;
      const target = previousFocusRef.current;
      previousFocusRef.current = null;
      if (invokerRef) invokerRef.current = null;
      if (!blocked) {
        const fallback = fallbackFocusRef?.current ?? null;
        if (canFocus(target)) target.focus();
        else if (canFocus(fallback)) fallback.focus();
      }
    }
  }, [open, blocked, dialogRef, invokerRef, fallbackFocusRef]);

  useEffect(() => {
    if (!open || blocked) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229) return;
      const dialog = dialogRef.current;
      if (!dialog) return;
      if (event.key === "Escape") {
        event.preventDefault();
        if (!busyRef.current) onDismissRef.current();
        return;
      }
      if (event.key !== "Tab") return;
      const items = getFocusableElements(dialog);
      if (items.length === 0) {
        event.preventDefault();
        dialog.focus();
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      const current = document.activeElement;
      const wrap =
        !dialog.contains(current) ||
        current === dialog ||
        current === (event.shiftKey ? first : last);
      if (wrap) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus();
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [open, blocked, dialogRef]);
}

export default function App({ bridge: injected }: AppProps) {
  const bridge = useMemo(() => injected ?? createRuntimeBridge(), [injected]);
  const m = useMailbox(bridge);
  const {
    state,
    snapshot,
    selectedConversation,
    selectedMessages,
    selectedPage,
  } = m;
  const [settingsOpen, setSettingsOpen] = useState(false);
  const nowMs = Date.now();

  const conversationListRef = useRef<HTMLDivElement | null>(null);
  const messageEndRef = useRef<HTMLDivElement | null>(null);
  const composerInputRef = useRef<HTMLTextAreaElement | null>(null);
  const quoteInvokerRef = useRef<HTMLElement | null>(null);
  const quoteDialogRef = useRef<HTMLDivElement | null>(null);
  const closeDialogRef = useRef<HTMLDivElement | null>(null);
  const quoteDialogOpen = Boolean(m.quoteDialog);

  useEffect(() => {
    if (!m.quoteBusy && !quoteDialogOpen) {
      quoteInvokerRef.current = null;
    }
  }, [m.quoteBusy, quoteDialogOpen]);

  useModalDialog(
    quoteDialogRef,
    quoteDialogOpen,
    m.closeDialogOpen,
    Boolean(m.quoteDialog?.submitting),
    () => m.cancelQuote(),
    quoteInvokerRef,
    composerInputRef,
  );
  useModalDialog(
    closeDialogRef,
    m.closeDialogOpen,
    false,
    m.closeBusy,
    () => m.cancelCloseDialog(),
  );
  const [liveAnnouncement, setLiveAnnouncement] = useState("");
  const liveTrackRef = useRef<{
    init: boolean;
    peer: string | null;
    total: number;
    lastId: string | null;
    pending: string | null;
  }>({ init: false, peer: null, total: 0, lastId: null, pending: null });

  useEffect(() => {
    const container = conversationListRef.current;
    if (!container) return;
    const selected = container.querySelector<HTMLElement>(
      '[aria-current="true"]',
    );
    if (selected && typeof selected.scrollIntoView === "function") {
      selected.scrollIntoView({ block: "nearest" });
    }
  }, [state.leftScrollNonce]);

  useEffect(() => {
    const target = messageEndRef.current;
    if (target && typeof target.scrollIntoView === "function") {
      target.scrollIntoView({ block: "end" });
    }
  }, [state.rightScrollNonce, state.selectedPeer]);

  useEffect(() => {
    if (!snapshot) return;
    const peer = state.selectedPeer;
    const total = snapshot.stats.messages;
    const latest: MessageDto | undefined =
      selectedMessages[selectedMessages.length - 1];
    const t = liveTrackRef.current;
    if (!t.init) {
      liveTrackRef.current = {
        init: true,
        peer,
        total,
        lastId: latest?.id ?? null,
        pending: null,
      };
      return;
    }
    const grew = total > t.total;
    t.total = total;
    if (peer !== t.peer) {
      t.peer = peer;
      t.lastId = null;
      t.pending = grew && peer ? peer : null;
      if (!t.pending) {
        setLiveAnnouncement("");
        if (!selectedPage.loading && latest) t.lastId = latest.id;
        return;
      }
    } else if (grew && peer) t.pending = peer;
    if (!latest || selectedPage.loading) return;
    const pending = t.pending === peer && peer !== null;
    if (pending && latest.id === t.lastId) return;
    if (pending || (t.lastId !== null && latest.id !== t.lastId)) {
      t.pending = null;
      t.lastId = latest.id;
      if (peer && !selectedPage.loadingOlder && latest.direction === "in") {
        setLiveAnnouncement(`收到来自 ${peer} 的新短信：${latest.body}`);
      }
    } else if (t.lastId === null) t.lastId = latest.id;
  }, [
    snapshot,
    state.selectedPeer,
    selectedMessages,
    selectedPage.loading,
    selectedPage.loadingOlder,
  ]);

  if (!snapshot) {
    const fatal = state.phase === "fatal";
    return (
      <main className="boot-screen">
        <div className="boot-card">
          <div className="brand-mark" aria-hidden="true">
            信
          </div>
          <h1>Air8783H 短信</h1>
          {fatal ? (
            <>
              <p role="alert" className="fatal-text">
                后台服务无法连接：
                {state.fatalError ??
                  state.transportError?.message ??
                  "未知错误"}
              </p>
              <button
                className="primary-button"
                onClick={() => m.retryConnection()}
              >
                重试连接
              </button>
            </>
          ) : (
            <>
              <div className="spinner" aria-hidden="true" />
              <p>正在连接 Rust 后台服务并读取本地快照…</p>
              {state.transport === "offline" && (
                <button
                  className="primary-button"
                  onClick={() => m.retryConnection()}
                >
                  立即重试
                </button>
              )}
            </>
          )}
        </div>
      </main>
    );
  }

  const prefs = snapshot.preferences;
  const wallpaper = findWallpaperPreset(prefs.background);
  const customUrl =
    !wallpaper &&
    prefs.background &&
    isSafeWallpaperUrl(m.desktopInfo.state.backgroundUrl)
      ? m.desktopInfo.state.backgroundUrl
      : null;
  const escapedWallpaperUrl = customUrl?.replace(
    /["'()\\\r\n]/g,
    (char) => `\\${(char.codePointAt(0) ?? 0).toString(16)} `,
  );
  const wallpaperStyle = escapedWallpaperUrl
    ? { backgroundImage: `url("${escapedWallpaperUrl}")` }
    : undefined;
  const wallpaperClass =
    wallpaper && wallpaper.id !== "" ? wallpaper.className : "";
  const connectionCopy = m.online
    ? describeConnection(snapshot.connection)
    : describeOffline(state.transportError?.message);
  const capabilities = snapshot.capabilities;
  const canCompose = m.online && capabilities.smsTx;
  const sendDisabledReason = !m.online
    ? "后台服务离线 · 当前为只读缓存"
    : !capabilities.smsTx
      ? "当前固件只支持接收；安全本地发送需更新固件。"
      : "输入内容后发送，发送前会确认预计条数与费用。";
  const selectedTitle = selectedConversation?.peer ?? state.selectedPeer;
  const draftLength = countUnicodeScalars(m.selectedDraft);
  const composerBusy = m.quoteBusy || Boolean(m.quoteDialog?.submitting);

  let lastDay = "";
  const renderedMessages: Array<
    | { kind: "date"; key: string; label: string }
    | { kind: "message"; key: string; message: MessageDto }
  > = [];
  for (const message of selectedMessages) {
    const key = dayKey(message.occurredAt);
    if (key !== lastDay) {
      renderedMessages.push({
        kind: "date",
        key: `date-${key}`,
        label: formatDateHeader(message.occurredAt, nowMs),
      });
      lastDay = key;
    }
    renderedMessages.push({ kind: "message", key: message.id, message });
  }

  return (
    <div className={`app-frame ${wallpaperClass}`} style={wallpaperStyle}>
      <div className={`wallpaper-veil dim-${prefs.dim}`} aria-hidden="true" />
      <div className="app-shell">
        <aside className="sidebar" aria-label="会话列表">
          <header className="sidebar-header">
            <div className="brand-row">
              <div className="brand-mark" aria-hidden="true">
                信
              </div>
              <div>
                <div className="brand-title">短信</div>
                <div className="brand-subtitle">Rust 接收守护 · 本地私密</div>
              </div>
            </div>
            <div
              className={`status-pill tone-${connectionCopy.tone}`}
              title={connectionCopy.detail}
              role="status"
            >
              <span className="status-dot" aria-hidden="true" />
              {connectionCopy.label}
            </div>
          </header>

          <div className="search-box">
            <span className="search-icon" aria-hidden="true">
              ⌕
            </span>
            <input
              aria-label="搜索号码或内容"
              placeholder="搜索号码或内容…"
              value={state.searchQuery}
              onChange={(event) => m.setSearchQuery(event.target.value)}
              onKeyDown={(event) => {
                if (
                  event.nativeEvent.isComposing ||
                  event.nativeEvent.keyCode === 229 ||
                  event.keyCode === 229
                )
                  return;
                if (event.key === "Escape") m.setSearchQuery("");
              }}
            />
            {state.searchLoading && (
              <span className="mini-spinner" aria-label="搜索中" />
            )}
          </div>

          {!m.online && (
            <div className="offline-banner" role="alert">
              <span>只读缓存 · 后台服务离线，正在自动重连</span>
              <button onClick={() => m.retryConnection()}>重试</button>
            </div>
          )}

          <div
            className="conversation-list"
            ref={conversationListRef}
            role="list"
            aria-label="会话"
          >
            {m.visibleConversations.length === 0 && (
              <div className="empty-list">
                {state.searchQuery.trim() ? "没有匹配的会话" : "还没有短信"}
              </div>
            )}
            {m.visibleConversations.map((conversation) => {
              const active = state.selectedPeer === conversation.peer;
              return (
                <div
                  key={conversation.peer}
                  role="listitem"
                  style={{ display: "contents" }}
                >
                  <button
                    type="button"
                    className={`conversation-item${active ? " active" : ""}`}
                    aria-current={active ? "true" : undefined}
                    aria-label={`${conversation.peer}，${conversation.preview || "无内容"}`}
                    onClick={() => m.selectConversation(conversation.peer)}
                  >
                    <span
                      className="avatar"
                      style={{ backgroundColor: avatarColor(conversation.peer) }}
                      aria-hidden="true"
                    >
                      {avatarInitial(conversation.peer)}
                    </span>
                    <span className="conversation-main">
                      <span className="conversation-topline">
                        <span className="peer-name">{conversation.peer}</span>
                        <span className="conversation-time">
                          {formatListTime(conversation.lastMessageAt, nowMs)}
                        </span>
                      </span>
                      <span className="conversation-preview">
                        {conversation.preview || "（空消息）"}
                      </span>
                    </span>
                    {conversation.unreadCount > 0 && (
                      <span
                        className="unread-badge"
                        aria-label={`${conversation.unreadCount} 条未读`}
                      >
                        {formatUnreadBadge(conversation.unreadCount)}
                      </span>
                    )}
                  </button>
                </div>
              );
            })}
          </div>
        </aside>

        <section className="chat-pane" aria-label="短信会话">
          {!selectedTitle ? (
            <div className="empty-chat">
              <div className="empty-chat-icon" aria-hidden="true">
                ✉
              </div>
              <h2>选择左侧会话查看短信</h2>
              <p>新短信到达时会自动置顶、选中并显示正文。</p>
            </div>
          ) : (
            <>
              <header className="chat-header">
                <div className="chat-peer">
                  <h1>{selectedTitle}</h1>
                  <p>
                    {selectedConversation
                      ? `共 ${selectedMessages.length} 条已加载短信`
                      : "历史短信加载中…"}
                  </p>
                </div>
                <div className="chat-actions">
                  <button
                    type="button"
                    className="ghost-button"
                    onClick={() => void m.copyAll()}
                    disabled={selectedMessages.length === 0}
                  >
                    复制全部
                  </button>
                  <button
                    type="button"
                    className="ghost-button"
                    onClick={() => m.markSelectedRead()}
                    disabled={
                      !m.online ||
                      !selectedConversation ||
                      selectedConversation.unreadCount === 0
                    }
                  >
                    标为已读
                  </button>
                </div>
              </header>

              <div className="messages" aria-label="消息记录">
                {selectedPage.error && (
                  <div className="inline-error" role="alert">
                    加载失败：{selectedPage.error}
                    <button
                      onClick={() =>
                        selectedMessages.length === 0
                          ? m.retrySelectedMessages()
                          : m.loadOlder()
                      }
                    >
                      重试
                    </button>
                  </div>
                )}
                {selectedPage.nextBeforeId && (
                  <div className="load-older-wrap">
                    <button
                      type="button"
                      className="load-older"
                      disabled={selectedPage.loadingOlder || !m.online}
                      onClick={() => m.loadOlder()}
                    >
                      {selectedPage.loadingOlder
                        ? "正在加载…"
                        : "加载更早的短信"}
                    </button>
                  </div>
                )}
                {selectedPage.loading && selectedMessages.length === 0 && (
                  <div className="messages-loading">
                    <span className="mini-spinner" /> 正在读取本地短信…
                  </div>
                )}
                {!selectedPage.loading &&
                  selectedMessages.length === 0 &&
                  !selectedPage.error && (
                    <div className="messages-empty">
                      这个会话还没有已加载的短信。
                    </div>
                  )}
                {renderedMessages.map((item) =>
                  item.kind === "date" ? (
                    <div className="date-divider" key={item.key}>
                      <span>{item.label}</span>
                    </div>
                  ) : (
                    <article
                      className={`message-row ${item.message.direction}`}
                      key={item.key}
                      data-direction={item.message.direction}
                    >
                      <div className="message-bubble">
                        <div className="message-body">{item.message.body}</div>
                      </div>
                      <div className="message-meta">
                        <span>
                          {formatMessageTime(item.message.occurredAt)}
                        </span>
                        {item.message.direction === "out" && (
                          <span
                            className={`delivery delivery-${item.message.status}`}
                          >
                            {messageStatusLabel(item.message)}
                            {item.message.jobRequestId
                              ? ` · ${truncateId(item.message.jobRequestId, 8)}`
                              : ""}
                          </span>
                        )}
                      </div>
                    </article>
                  ),
                )}
                <div
                  ref={messageEndRef}
                  className="scroll-anchor"
                  aria-hidden="true"
                />
              </div>

              <footer className="composer">
                {m.composerError && (
                  <div className="composer-error" role="alert">
                    <span>{m.composerError}</span>
                    <button
                      type="button"
                      aria-label="关闭错误提示"
                      onClick={() => m.dismissComposerError()}
                    >
                      ×
                    </button>
                  </div>
                )}
                <div
                  className={`composer-box${!canCompose ? " disabled" : ""}`}
                >
                  <textarea
                    ref={composerInputRef}
                    aria-label="短信内容"
                    placeholder={sendDisabledReason}
                    value={m.selectedDraft}
                    disabled={!canCompose || composerBusy}
                    rows={2}
                    onChange={(event) => m.updateDraft(event.target.value)}
                    onKeyDown={(event) => {
                      if (
                        event.nativeEvent.isComposing ||
                        event.nativeEvent.keyCode === 229 ||
                        event.keyCode === 229
                      )
                        return;
                      if (event.key === "Enter" && !event.shiftKey) {
                        event.preventDefault();
                        if (
                          canCompose &&
                          !composerBusy &&
                          m.selectedDraft.trim()
                        ) {
                          quoteInvokerRef.current = event.currentTarget;
                          void m.requestQuote(
                            state.selectedPeer!,
                            m.selectedDraft,
                          );
                        }
                      }
                    }}
                  />
                  <div className="composer-side">
                    {canCompose && (
                      <span
                        className={`char-count${draftLength > snapshot.send.maxUnicodeScalars ? " over" : ""}`}
                      >
                        {draftLength}/{snapshot.send.maxUnicodeScalars}
                      </span>
                    )}
                    <button
                      type="button"
                      className="send-button"
                      disabled={
                        !canCompose || composerBusy || !m.selectedDraft.trim()
                      }
                      onClick={(event) => {
                        if (!state.selectedPeer) return;
                        quoteInvokerRef.current = event.currentTarget;
                        void m.requestQuote(state.selectedPeer, m.selectedDraft);
                      }}
                    >
                      {m.quoteBusy ? "获取报价…" : "发送"}
                    </button>
                  </div>
                </div>
                <div
                  className={`composer-note${!capabilities.smsTx ? " locked" : ""}`}
                >
                  {sendDisabledReason}
                  {capabilities.smsTx && (
                    <span>
                      {" "}
                      · 发送前必须二次确认预计条数与运营商短信费用 · 支持中文、emoji
                      与自动级联长短信，运营商按实际分片计费
                    </span>
                  )}
                </div>
              </footer>
            </>
          )}
        </section>

        <footer className="status-bar">
          <div className="status-left">
            <span
              className={`status-dot tone-${connectionCopy.tone}`}
              aria-hidden="true"
            />
            <span title={connectionCopy.detail}>{connectionCopy.footer}</span>
            {m.online && (
              <span className="version-chip">
                协议 v{snapshot.protocol} · daemon {snapshot.daemonVersion}
              </span>
            )}
          </div>
          <div className="status-right">
            <span>
              共 {snapshot.stats.conversations} 个会话 /{" "}
              {snapshot.stats.messages} 条
            </span>
            <button
              type="button"
              className="settings-trigger"
              onClick={() => {
                setSettingsOpen((open) => !open);
              }}
            >
              <span aria-hidden="true">⚙</span> 设置
            </button>
          </div>
        </footer>
      </div>

      <SettingsOverlay
        m={m}
        open={settingsOpen}
        onClose={() => setSettingsOpen(false)}
      />

      {m.quoteDialog && (
        <div className="modal-backdrop" role="presentation">
          <div
            ref={quoteDialogRef}
            className="modal-card quote-card"
            role="dialog"
            aria-modal="true"
            aria-labelledby="quote-title"
            tabIndex={-1}
          >
            <h2 id="quote-title">确认发送短信</h2>
            <div className="quote-summary">
              <div>
                <span>收件人</span>
                <strong>{m.quoteDialog.peer}</strong>
              </div>
              <div>
                <span>预计短信条数</span>
                <strong>{m.quoteDialog.quote.parts} 条</strong>
              </div>
              <div>
                <span>发送通道</span>
                <strong>USB 本地安全桥</strong>
              </div>
            </div>
            <p className="quote-body">{m.quoteDialog.body}</p>
              <p className="fee-notice">{m.quoteDialog.quote.noticeText}</p>
              {m.quoteDialog.quote.encoding && (
                <p className="quote-encoding">
                  预计编码：{m.quoteDialog.quote.encoding === 'ucs2' ? 'UCS2（中文、emoji 等 Unicode）' : 'GSM-7（GSM 英文字符）'} · 预计 {m.quoteDialog.quote.parts} 个分片
                </p>
              )}
              <p className="quote-limit">
                中文、emoji 等 Unicode 内容按 UCS2 分片，纯 GSM
                字符按 GSM-7 分片；超出单条容量时模组自动拆为级联长短信，收件手机通常会拼成一条显示，运营商按实际分片计费。模组接受任务不代表已送达，只有各分片都收到运营商成功回执才显示整条送达。
              </p>
            {m.quoteDialog.error && (
              <div className="inline-error" role="alert">
                {m.quoteDialog.error}
                {m.quoteDialog.expired && (
                  <button onClick={() => m.retryQuote()}>重新报价</button>
                )}
              </div>
            )}
            <div className="modal-actions">
              <button
                type="button"
                className="ghost-button"
                onClick={() => m.cancelQuote()}
                disabled={m.quoteDialog.submitting}
              >
                取消，保留草稿
              </button>
              <button
                type="button"
                className="primary-button danger-button"
                disabled={m.quoteDialog.submitting || m.quoteDialog.expired}
                onClick={() => void m.confirmQuote()}
              >
                {m.quoteDialog.submitting
                  ? "正在提交…"
                  : `确认发送（预计 ${m.quoteDialog.quote.parts} 条）`}
              </button>
            </div>
          </div>
        </div>
      )}

      {m.closeDialogOpen && (
        <div className="modal-backdrop" role="presentation">
          <div
            ref={closeDialogRef}
            className="modal-card close-card"
            role="dialog"
            aria-modal="true"
            aria-labelledby="close-title"
            tabIndex={-1}
          >
            <h2 id="close-title">关闭 Air8783H 短信</h2>
            <p>要让后台继续接收短信，还是完全退出？</p>
            {m.closeError && (
              <div className="inline-error" role="alert">
                {m.closeError}
              </div>
            )}
            <div className="modal-actions">
              <button
                type="button"
                className="ghost-button"
                onClick={() => m.cancelCloseDialog()}
                disabled={m.closeBusy}
              >
                取消
              </button>
              <button
                type="button"
                className="ghost-button"
                onClick={() => void m.resolveCloseDecision("minimize", true)}
                disabled={m.closeBusy}
              >
                最小化到托盘
              </button>
              <button
                type="button"
                className="primary-button danger-button"
                onClick={() => void m.resolveCloseDecision("exit", true)}
                disabled={m.closeBusy}
              >
                退出程序
              </button>
            </div>
          </div>
        </div>
      )}

      <div
        aria-live="polite"
        aria-atomic="true"
        style={{
          position: "absolute",
          width: 1,
          height: 1,
          top: 0,
          left: 0,
          margin: -1,
          padding: 0,
          overflow: "hidden",
          clip: "rect(0, 0, 0, 0)",
          whiteSpace: "nowrap",
          border: 0,
        }}
      >
        {liveAnnouncement}
      </div>

      {m.toast && (
        <div className={`toast toast-${m.toast.tone}`} role="status">
          <span>{m.toast.text}</span>
          <button
            type="button"
            aria-label="关闭提示"
            onClick={() => m.dismissToast()}
          >
            ×
          </button>
        </div>
      )}
    </div>
  );
}

type Mailbox = ReturnType<typeof useMailbox>;

function SettingsOverlay({
  m,
  open,
  onClose,
}: {
  m: Mailbox;
  open: boolean;
  onClose: () => void;
}) {
  const prefs = m.snapshot?.preferences;
  if (!prefs || !open) return null;
  const presetId = prefs.background;
  const currentPreset = findWallpaperPreset(presetId);
  const customUrl = isSafeWallpaperUrl(m.desktopInfo.state.backgroundUrl)
    ? m.desktopInfo.state.backgroundUrl
    : null;
  const desktop = m.desktopInfo.state;
  return (
    <div className="settings-panel" role="dialog" aria-label="设置面板">
      <div className="settings-content">
        <button
          type="button"
          className="settings-close"
          aria-label="关闭设置"
          onClick={onClose}
        >
          ×
        </button>
        <section>
          <h3>背景</h3>
          <div className="wallpaper-grid">
            {WALLPAPER_PRESETS.map((preset) => (
              <button
                type="button"
                key={preset.id || "none"}
                className={`wallpaper-choice ${preset.className}${presetId === preset.id ? " selected" : ""}`}
                disabled={m.settingsBusy || !m.online}
                onClick={() =>
                  void m.updatePreferences(
                    { background: preset.id },
                    `已切换背景：${preset.label}`,
                  )
                }
              >
                <span>{preset.label}</span>
                <small>{preset.hint}</small>
              </button>
            ))}
          </div>
          <button
            type="button"
            className="ghost-button wide-button"
            disabled={m.settingsBusy || !m.online}
            onClick={() => void m.importWallpaper()}
          >
            选择本地图片…
          </button>
          {customUrl && !currentPreset && (
            <p className="settings-hint">当前使用自定义壁纸</p>
          )}
        </section>
        <section>
          <h3>背景浓度</h3>
          <div className="segmented">
            {DIM_OPTIONS.map((option) => (
              <button
                type="button"
                key={option.value}
                className={prefs.dim === option.value ? "selected" : ""}
                title={option.hint}
                disabled={m.settingsBusy || !m.online}
                onClick={() =>
                  void m.updatePreferences(
                    { dim: option.value as DimLevel },
                    `背景浓度：${option.label}`,
                  )
                }
              >
                {option.label}
              </button>
            ))}
          </div>
        </section>
        <section>
          <h3>关闭窗口时</h3>
          <div className="choice-stack">
            {CLOSE_ACTIONS.map((option) => (
              <button
                type="button"
                key={option.value || "ask"}
                className={prefs.closeAction === option.value ? "selected" : ""}
                disabled={m.settingsBusy || !m.online}
                onClick={() =>
                  void m.updatePreferences(
                    { closeAction: option.value as CloseAction },
                    `关闭窗口：${option.label}`,
                  )
                }
              >
                <strong>{option.label}</strong>
                <small>{option.hint}</small>
              </button>
            ))}
          </div>
        </section>
        <section>
          <h3>系统</h3>
          <label className="toggle-row">
            <input
              type="checkbox"
              checked={desktop.autostart}
              disabled={
                m.autostartBusy || !desktop.autostartSupported || !m.online
              }
              onChange={(event) => void m.setAutostart(event.target.checked)}
            />
            <span>开机自启动后台收信</span>
          </label>
          <p className="settings-hint">
            {desktop.autostartSupported
              ? "仅当前用户生效，不安装系统服务。"
              : "当前环境不支持修改开机自启动。"}
          </p>
        </section>
        <section className="capability-box">
          <h3>发送能力</h3>
          <p>
            {m.snapshot?.capabilities.smsTx
              ? "本地发送桥已启用；每次发送前会确认预计条数与费用。"
              : "只收不发 · 当前固件没有本地发送桥，绝不会回退公共 MQTT。"}
          </p>
          <p className="settings-hint">
            短信费按 SIM 套餐额度/条数计；本应用不读取运营商账单。
          </p>
        </section>
      </div>
    </div>
  );
}
