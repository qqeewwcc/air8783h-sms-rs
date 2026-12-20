import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import App from './App';
import { createMockBridge } from './bridge';

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe('Air8783H desktop mailbox', () => {
  it('shows a newly received SMS immediately even when an old conversation is selected', async () => {
    const scrollSpy = vi.spyOn(Element.prototype, 'scrollIntoView');
    const bridge = createMockBridge();
    render(<App bridge={bridge} />);

    const oldHeading = await screen.findByRole('heading', { name: '13800000001' });
    expect(oldHeading).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /^10086000，/ }));
    expect(await screen.findByRole('heading', { name: '10086000' })).toBeInTheDocument();

    scrollSpy.mockClear();
    act(() => {
      bridge.injectIncoming({ peer: '13912345678', body: '刚到达的新短信，必须立即可见' });
    });

    expect(await screen.findByRole('heading', { name: '13912345678' })).toBeInTheDocument();
    expect(screen.getAllByText('刚到达的新短信，必须立即可见').length).toBeGreaterThan(0);
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /13912345678，刚到达的新短信/ })).toHaveAttribute('aria-current', 'true');
    });
    expect(scrollSpy).toHaveBeenCalled();
  });

  it('keeps compose disabled and explains the receive-only firmware gate', async () => {
    const bridge = createMockBridge();
    render(<App bridge={bridge} />);
    await screen.findByRole('heading', { name: '13800000001' });
    const textarea = screen.getByLabelText('短信内容');
    expect(textarea).toBeDisabled();
    expect(screen.getByRole('button', { name: '发送' })).toBeDisabled();
    expect(screen.getAllByText(/当前固件只支持接收；安全本地发送需更新固件/).length).toBeGreaterThan(0);
    expect(bridge.calls.some((call) => call.method === 'send.quote')).toBe(false);
  });

  it('requires a fee/parts confirmation before creating a send job when smsTx is advertised', async () => {
    const bridge = createMockBridge({ capabilities: { smsTx: true } });
    render(<App bridge={bridge} />);
    await screen.findByRole('heading', { name: '13800000001' });

    const textarea = screen.getByLabelText('短信内容');
    expect(textarea).toBeEnabled();
    fireEvent.change(textarea, { target: { value: '费用确认测试' } });
    fireEvent.click(screen.getByRole('button', { name: '发送' }));

    const dialog = await screen.findByRole('dialog', { name: '确认发送短信' });
    expect(dialog).toHaveTextContent('预计短信条数');
    expect(dialog).toHaveTextContent('本次通过 SIM 卡运营商短信发送，预计 1 条');
    expect(bridge.calls.some((call) => call.method === 'send.submit')).toBe(false);

    fireEvent.click(screen.getByRole('button', { name: /确认发送/ }));
    expect(await screen.findByText('已创建发送作业：待发送')).toBeInTheDocument();
    expect(bridge.calls.some((call) => call.method === 'send.submit')).toBe(true);
  });

  it('keeps per-conversation drafts when switching threads and copies the selected thread', async () => {
    const copied: string[] = [];
    const bridge = createMockBridge({ clipboard: { writeText: async (text) => { copied.push(text); } } });
    render(<App bridge={bridge} />);
    await screen.findByRole('heading', { name: '13800000001' });
    fireEvent.change(screen.getByLabelText('短信内容'), { target: { value: '给朋友的草稿' } });
    fireEvent.click(screen.getByRole('button', { name: /10086000，/ }));
    await screen.findByRole('heading', { name: '10086000' });
    fireEvent.click(screen.getByRole('button', { name: '复制全部' }));
    await waitFor(() => expect(copied).toHaveLength(1));
    expect(copied[0]).toContain('收到');
    expect(copied[0]).toContain('本月流量使用已过半');
  });

  it('ignores Escape in search during IME composition and clears on normal Escape', async () => {
    const bridge = createMockBridge();
    render(<App bridge={bridge} />);
    await screen.findByRole('heading', { name: '13800000001' });

    const searchInput = screen.getByLabelText('搜索号码或内容') as HTMLInputElement;
    fireEvent.change(searchInput, { target: { value: '10086' } });
    expect(searchInput.value).toBe('10086');

    fireEvent.keyDown(searchInput, { key: 'Escape', isComposing: true });
    expect(searchInput.value).toBe('10086');

    fireEvent.keyDown(searchInput, { key: 'Escape', keyCode: 229 });
    expect(searchInput.value).toBe('10086');

    fireEvent.keyDown(searchInput, { key: 'Escape' });
    expect(searchInput.value).toBe('');
  });

  it('ignores Enter in compose textarea during IME composition and requests quote on normal Enter', async () => {
    const bridge = createMockBridge({ capabilities: { smsTx: true } });
    render(<App bridge={bridge} />);
    await screen.findByRole('heading', { name: '13800000001' });

    const textarea = screen.getByLabelText('短信内容');
    fireEvent.change(textarea, { target: { value: 'IME 输入测试' } });

    fireEvent.keyDown(textarea, { key: 'Enter', isComposing: true });
    fireEvent.keyDown(textarea, { key: 'Enter', keyCode: 229 });
    expect(bridge.calls.some((call) => call.method === 'send.quote')).toBe(false);
    expect(screen.queryByRole('dialog', { name: '确认发送短信' })).not.toBeInTheDocument();

    fireEvent.keyDown(textarea, { key: 'Enter' });
    expect(await screen.findByRole('dialog', { name: '确认发送短信' })).toBeInTheDocument();
    expect(bridge.calls.some((call) => call.method === 'send.quote')).toBe(true);
  });

  it('keeps historical messages out of the polite live region on initial load and thread switch, and announces new inbound SMS', async () => {
    const bridge = createMockBridge();
    const { container } = render(<App bridge={bridge} />);
    await screen.findByRole('heading', { name: '13800000001' });

    const liveRegion = container.querySelector('[aria-live="polite"]');
    expect(liveRegion).toBeInTheDocument();
    expect(liveRegion).toHaveTextContent('');

    fireEvent.click(screen.getByRole('button', { name: /^10086000，/ }));
    await screen.findByRole('heading', { name: '10086000' });
    expect(liveRegion).toHaveTextContent('');

    act(() => {
      bridge.injectIncoming({ peer: '13912345678', body: '新到达的实时通知短信' });
    });

    await waitFor(() => {
      expect(liveRegion).toHaveTextContent('收到来自 13912345678 的新短信：新到达的实时通知短信');
    });
  });

  it('focuses inside quote dialog, traps Tab, and restores focus on Escape', async () => {
    const bridge = createMockBridge({ capabilities: { smsTx: true } });
    render(<App bridge={bridge} />);
    await screen.findByRole('heading', { name: '13800000001' });

    const textarea = screen.getByLabelText('短信内容');
    fireEvent.change(textarea, { target: { value: '焦点管理测试' } });
    const sendBtn = screen.getByRole('button', { name: '发送' });
    sendBtn.focus();
    fireEvent.click(sendBtn);

    const dialog = await screen.findByRole('dialog', { name: '确认发送短信' });
    const buttons = within(dialog).getAllByRole('button');
    expect(buttons[0]).toHaveFocus();
    fireEvent.keyDown(document, { key: 'Tab', shiftKey: true });
    expect(buttons[buttons.length - 1]).toHaveFocus();
    fireEvent.keyDown(document, { key: 'Tab' });
    expect(buttons[0]).toHaveFocus();
    fireEvent.keyDown(document, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: '确认发送短信' })).not.toBeInTheDocument());
    expect(sendBtn).toHaveFocus();
  });
});
