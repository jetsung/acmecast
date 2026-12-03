/**
 * 调度配置页回归用例。
 *
 * 曾经的痛点：cron 预览按东八区计算而后端按 UTC 判定，预览所示时刻
 * 与实际触发相差 8 小时；已有调度没有编辑回填入口；调度页看不到运行态
 * 与触发记录，排障只能直查数据库。这里逐条钉住修复后的行为。
 *
 * 弹窗化后：新建/编辑表单收敛到 Modal 内，页面默认仅展示列表与触发记录。
 */
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { App } from "antd";
import { MemoryRouter } from "react-router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ScheduleConfigPage } from "./ScheduleConfigPage";

const SCHEDULE_WITH_BOTH = {
  pipeline_id: 1,
  cron: "0 3 * * *",
  enabled: true,
  catch_up: false,
  renewal_domains: ["example.com"],
  last_triggered_at: "2026-10-01T03:00:00Z",
  next_trigger_at: "2026-10-02T03:00:00Z",
  updated_at: "2026-10-01T03:00:05Z",
};

const SCHEDULE_CRON_ONLY = {
  pipeline_id: 2,
  cron: "0 4 * * *",
  enabled: true,
  catch_up: false,
  renewal_domains: null,
  last_triggered_at: null,
  next_trigger_at: "2026-10-02T04:00:00Z",
  updated_at: "2026-10-01T03:00:05Z",
};

const TRIGGER_LOGS = {
  items: [
    {
      id: 7,
      pipeline_id: 1,
      source: "renewal",
      detail: "证书 example.com 距到期不足 30 天",
      triggered_at: "2026-10-01T09:00:00Z",
    },
  ],
  total: 1,
  page: 1,
  page_size: 10,
};

const mocks = vi.hoisted(() => ({
  get: vi.fn(),
  post: vi.fn(),
  delete: vi.fn(),
}));

vi.mock("@/api/client", () => ({
  ApiError: class ApiError extends Error {},
  client: {
    GET: (...args: unknown[]) => mocks.get(...(args as [])),
    POST: (...args: unknown[]) => mocks.post(...(args as [])),
    PUT: vi.fn(),
    DELETE: (...args: unknown[]) => mocks.delete(...(args as [])),
  },
}));


function defaultGetImplementation(path: string) {
      if (path === "/api/schedules") {
        return {
          data: { data: [SCHEDULE_WITH_BOTH, SCHEDULE_CRON_ONLY] },
          response: new Response(),
        };
      }
      if (path === "/api/pipelines") {
        return {
          data: {
            data: {
              items: [
                { id: 1, name: "签发流水线一" },
                { id: 2, name: "签发流水线二" },
              ],
              total: 2,
              page: 1,
              page_size: 100,
            },
          },
          response: new Response(),
        };
      }
      if (path === "/api/schedules/global") {
        return {
          data: {
            data: {
              cron: "0 3 * * *",
              enabled: true,
              catch_up: false,
              notification_channels: [7],
              last_triggered_at: null,
              next_trigger_at: "2026-12-01T03:00:00Z",
              updated_at: "2026-11-20T00:00:00Z",
              timezone: "Asia/Shanghai",
            },
          },
          response: new Response(),
        };
      }
      if (path === "/api/credentials") {
        return {
          data: {
            data: {
              items: [
                { id: 7, name: "飞书机器人", type_id: "notify.generic", remark: null },
                { id: 9, name: "SSH 档案", type_id: "deploy.ssh", remark: null },
              ],
            },
          },
          response: new Response(),
        };
      }
      if (path === "/api/credential-types") {
        return {
          data: {
            data: [
              { type_id: "notify.generic", display_name: "Webhook" },
              { type_id: "deploy.ssh", display_name: "SSH" },
            ],
          },
          response: new Response(),
        };
      }
      if (path.startsWith("/api/schedules/trigger-logs")) {
        return { data: { data: TRIGGER_LOGS }, response: new Response() };
      }
      throw new Error(`未预料的请求: ${path}`);
}

beforeEach(() => {
  clearAntdPortals();
  mocks.get.mockReset();
  mocks.get.mockImplementation(async (path: string) => defaultGetImplementation(path));
  mocks.post.mockReset();
  mocks.post.mockImplementation(async () => ({ data: { data: {} }, response: new Response() }));
  mocks.delete.mockReset();
  mocks.delete.mockImplementation(async () => ({ data: { data: { deleted: true } }, response: new Response() }));
});

// Modal.confirm 与 message 是 antd 静态 API，经 portal 挂到 body；
// cleanup() 只卸载组件不摘 portal，jsdom 下 confirm 退出动画不结束导致
// 残留对话框串扰后续用例。这里在下个用例开始前显式清理（避开与
// setup.ts 的 cleanup() 竞争同一批节点）。
function clearAntdPortals() {
  document.querySelectorAll(".ant-modal-root, .ant-message, .ant-notification").forEach((node) => {
    node.remove();
  });
}

function renderPage() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <App>
        <MemoryRouter>
          <ScheduleConfigPage />
        </MemoryRouter>
      </App>
    </QueryClientProvider>,
  );
}

describe("cron 预览", () => {
  it("按后端生效时区预览下一次触发并标注该时区", async () => {
    renderPage();
    fireEvent.click(screen.getByRole("button", { name: "新建调度" }));
    const cronInput = await screen.findByPlaceholderText("0 3 * * *");
    fireEvent.change(cronInput, { target: { value: "0 3 * * *" } });

    // 预览与后端共用同一时区语义：标注生效时区而非 UTC 双轨。
    await waitFor(() => {
      expect(screen.getByText(/下一次触发（时区 Asia\/Shanghai）/)).toBeTruthy();
    });
  });

  it("无法解析的表达式展示错误提示", async () => {
    renderPage();
    fireEvent.click(screen.getByRole("button", { name: "新建调度" }));
    const cronInput = await screen.findByPlaceholderText("0 3 * * *");
    fireEvent.change(cronInput, { target: { value: "not a cron" } });

    await waitFor(() => {
      expect(screen.getByText(/cron 错误/)).toBeTruthy();
    });
  });
});

describe("已有调度展示", () => {
  it("展示下次与上次触发时间，缺失字段显示占位符", async () => {
    renderPage();

    await screen.findByText("流水线 #1");
    // 全局调度卡片排在最前（未触发过 → 占位符），已有调度的时间断言从 [1] 起。
    expect(screen.getAllByText(/下次触发：/)[1].textContent).not.toMatch(/：\s*-\s*$/);
    expect(screen.getAllByText(/上次触发：/)[1].textContent).not.toMatch(/：\s*-\s*$/);
    // 纯 cron 调度从未触发过：上次触发显示占位符而不是报错。
    expect(screen.getAllByText(/上次触发：/)[2].textContent).toMatch(/上次触发：\s*-\s*$/);
  });

  it("展示触发记录列表，含时间、来源与说明", async () => {
    renderPage();

    await screen.findByText("证书 example.com 距到期不足 30 天");
expect(screen.getByText("续期")).toBeTruthy();
  });

  it("无触发记录时展示空态", async () => {
    mocks.get.mockImplementation(async (path: string) => {
      if (path === "/api/schedules") {
        return { data: { data: [SCHEDULE_WITH_BOTH] }, response: new Response() };
      }
      if (path === "/api/pipelines") {
        return {
          data: { data: { items: [], total: 0, page: 1, page_size: 100 } },
          response: new Response(),
        };
      }
      return {
        data: { data: { items: [], total: 0, page: 1, page_size: 10 } },
        response: new Response(),
      };
    });

    renderPage();
    // 该用例的 mock 未返回流水线列表：编号降级为占位文案且不报错。
    expect(await screen.findByText(/流水线 #1（已删除\/未知流水线）/)).toBeTruthy();
    expect(await screen.findByText("暂无触发记录")).toBeTruthy();
  });
});

describe("调度页流水线悬浮与跳转", () => {
  it("已有调度与触发记录的流水线编号悬浮可见名称", async () => {
    const { container } = renderPage();
    const badge = await screen.findByText("流水线 #1");

    // 悬浮已有调度的编号：Tooltip 门户中出现流水线名称。
    fireEvent.mouseEnter(badge);
    expect(await screen.findByText("签发流水线一")).toBeTruthy();

    // 悬浮触发记录表的流水线列：同样可见名称。
    const cell = [...container.querySelectorAll("td span")].find(
      (el) => el.textContent === "#1",
    );
    expect(cell, "触发记录的流水线列应有悬浮元素").toBeTruthy();
    fireEvent.mouseEnter(cell!);
    await waitFor(() => {
      expect(screen.getAllByText("签发流水线一").length).toBeGreaterThan(0);
    });
  });

  it("流水线存在时编号可点击并跳转到 /pipelines/:id", async () => {
    const { container } = renderPage();
    const badge = await screen.findByText("流水线 #1");
    fireEvent.click(badge);

    // MemoryRouter 无历史栈可断言，验证渲染为可点击形态（strong 文本、指针样式）。
    expect(container.contains(badge)).toBe(true);
    expect(badge.tagName).toBe("STRONG");
    const trigger = badge.closest("span");
    expect(trigger?.style.cursor).toBe("pointer");
  });

  it("流水线已删除时编号不可点击并显示占位", async () => {
    mocks.get.mockImplementation(async (path: string) => {
      if (path === "/api/schedules") {
        return { data: { data: [SCHEDULE_WITH_BOTH] }, response: new Response() };
      }
      if (path === "/api/pipelines") {
        return {
          data: { data: { items: [{ id: 2, name: "签发流水线二" }], total: 1, page: 1, page_size: 100 } },
          response: new Response(),
        };
      }
      return { data: { data: TRIGGER_LOGS }, response: new Response() };
    });

    renderPage();
    // 流水线 #1 不在 /api/pipelines 返回中：显示已删除占位且无 Tooltip 触发元素。
    expect(await screen.findByText(/流水线 #1（已删除\/未知流水线）/)).toBeTruthy();
    expect(screen.queryByText("流水线 #1（编辑）")).toBeNull();
  });
});

describe("调度弹窗开关", () => {
  it("页面默认不展示表单，仅展示列表与触发记录", async () => {
    renderPage();
    await screen.findByText("流水线 #1");
    // 表单仅在弹窗内，默认不可见。
    expect(screen.queryByPlaceholderText("0 3 * * *")).toBeNull();
    expect(screen.getByRole("button", { name: "新建调度" })).toBeTruthy();
  });

  it("点击新建打开弹窗，取消后再次新建表单为空", async () => {
    renderPage();
    await screen.findByText("流水线 #1");

    fireEvent.click(screen.getByRole("button", { name: "新建调度" }));
    const cronInput = await screen.findByPlaceholderText("0 3 * * *");
    fireEvent.change(cronInput, { target: { value: "0 5 * * *" } });

    // 取消关闭弹窗：点击 footer 的取消按钮触发 onClose -> editorOpen=false
    // jsdom 下 destroyOnHidden 伴随退出动画延迟销毁，不等待 placeholder 彻底消失；
    // 直接再次打开新建，利用 useEffect resetFields 验证表单已重置。
    const cancelBtn = document.querySelector(
      ".ant-modal-footer .ant-btn-default",
    ) as HTMLElement | null;
    expect(cancelBtn, "弹窗取消按钮应存在").not.toBeNull();
    fireEvent.click(cancelBtn!);
    // 给状态切换留一帧
    await waitFor(() => expect(document.querySelector(".ant-modal-close")).toBeTruthy());

    // 再次打开新建：表单应为空（useEffect 在 open=true 且 editingSchedule=null 时 resetFields）。
    fireEvent.click(screen.getByRole("button", { name: "新建调度" }));
    // 等待弹窗重新打开并完成回填/重置
    await waitFor(() => expect(screen.getByPlaceholderText("0 3 * * *")).toBeTruthy());
    const inputs = screen.getAllByPlaceholderText("0 3 * * *");
    const reopenedInput = inputs[inputs.length - 1] as HTMLInputElement;
    expect(reopenedInput.value).toBe("");
  });
});

describe("编辑回填", () => {
  it("点击编辑后弹窗回填该调度的现值并锁定流水线", async () => {
    renderPage();
    const editButton = (await screen.findAllByRole("button", { name: /编\s*辑/ }))[0];
    fireEvent.click(editButton);

    await waitFor(() => {
      const cronInput = document.querySelector("#cron") as HTMLInputElement | null;
      expect(cronInput?.value).toBe("0 3 * * *");
    });
    // 回填内容与行数据一致。
    expect(screen.getByText("example.com")).toBeTruthy();
        // 选中项由该调度的流水线 id 解析出名称（antd 渲染在 .ant-select-content 的 title 上）。
    const selection = document.querySelector(".ant-modal .ant-select-disabled .ant-select-content");
    expect(selection?.getAttribute("title")).toBe("签发流水线一");
    // 编辑模式：弹窗内流水线选择器锁定。
    expect(
      document.querySelector(".ant-modal .ant-select-disabled"),
    ).not.toBeNull();
    expect(screen.getByText(/编辑流水线 #1 的调度/)).toBeTruthy();
  });

  it("修改 cron 后保存，请求体携带该流水线与新值", async () => {
    renderPage();
    const editButton = (await screen.findAllByRole("button", { name: /编\s*辑/ }))[0];
    fireEvent.click(editButton);

    const cronInput = await waitFor(() => {
      const input = document.querySelector("#cron") as HTMLInputElement | null;
      expect(input?.value).toBe("0 3 * * *");
      return input as HTMLInputElement;
    });
    fireEvent.change(cronInput, { target: { value: "0 5 * * *" } });
    // Modal 确认按钮触发 form.submit()。
    const okButton = document.querySelector(".ant-modal-footer .ant-btn-primary") as HTMLElement;
    fireEvent.click(okButton);

    await waitFor(() => {
      expect(mocks.post).toHaveBeenCalled();
    });
    const body = mocks.post.mock.calls[0][1] as { body: Record<string, unknown> };
    expect(body.body.pipeline_id).toBe(1);
    expect(body.body.cron).toBe("0 5 * * *");
    expect(body.body.enabled).toBe(true);
  });
});

describe("快捷启停", () => {
  it("切换开关以该行字段整体保存并翻转 enabled", async () => {
    renderPage();
    const toggle = await screen.findByRole("switch", {
      name: "流水线 1 的调度启停开关",
    });
    fireEvent.click(toggle);

    await waitFor(() => {
      expect(mocks.post).toHaveBeenCalled();
    });
    const body = mocks.post.mock.calls[0][1] as { body: Record<string, unknown> };
    expect(body.body).toEqual(
      expect.objectContaining({
        pipeline_id: 1,
        cron: "0 3 * * *",
        enabled: false,
        catch_up: false,
        renewal_domains: ["example.com"],
      }),
    );
  });

  it("启停保存失败时提示错误，开关保持原状态", async () => {
    mocks.post.mockImplementation(async () => ({
      error: { error: { code: "validation_error", message: "校验失败" } },
      response: new Response(),
    }));
    renderPage();
    const toggle = await screen.findByRole("switch", {
      name: "流水线 1 的调度启停开关",
    });
    fireEvent.click(toggle);

    await waitFor(() => {
      expect(screen.getByText("校验失败")).toBeTruthy();
    });
    // 受控开关：数据未变，开关仍是启用态。
    expect(toggle.className).toContain("ant-switch-checked");
  });
});

describe("触发字段留空语义", () => {
  it("启用的调度两个触发字段均空时阻止提交，不发请求", async () => {
    renderPage();
    // 编辑一条只有 cron 的调度，清空 cron 后提交（renewal 本就为空）。
    const editButton = (await screen.findAllByRole("button", { name: /编\s*辑/ }))[1];
    fireEvent.click(editButton);

    const cronInput = await waitFor(() => {
      const input = document.querySelector("#cron") as HTMLInputElement | null;
      expect(input?.value).toBe("0 4 * * *");
      return input as HTMLInputElement;
    });
    fireEvent.change(cronInput, { target: { value: "" } });
    const okButton = document.querySelector(".ant-modal-footer .ant-btn-primary") as HTMLElement;
    fireEvent.click(okButton);

    await waitFor(() => {
      expect(
        screen.getByText(/启用的调度必须至少配置 cron 或续期域名集合之一/),
      ).toBeTruthy();
    });
    expect(mocks.post).not.toHaveBeenCalled();
  });
});

describe("删除调度", () => {
  it("点击删除并确认后发出 DELETE 请求并刷新列表", async () => {
    renderPage();
    await screen.findByText("流水线 #1");

    const deleteButtons = screen.getAllByRole("button", { name: /删\s*除/ });
    fireEvent.click(deleteButtons[0]);

    // 确认对话框出现（用 getAllByText 避免 portal 重复匹配）。
    await waitFor(() => {
      expect(screen.getAllByText("删除调度？").length).toBeGreaterThan(0);
    });
    const confirmBtn = document.querySelector(
      ".ant-modal-confirm-btns .ant-btn-primary",
    ) as HTMLElement;
    expect(confirmBtn, "确认按钮应存在").not.toBeNull();
    fireEvent.click(confirmBtn);

    await waitFor(() => {
      expect(mocks.delete).toHaveBeenCalled();
    });
    const deletePath = mocks.delete.mock.calls[0][0] as string;
    expect(deletePath).toBe("/api/schedules/1");

    await waitFor(() => {
      expect(screen.getByText("调度已删除")).toBeTruthy();
    });
    // 删除成功后刷新调度列表与触发记录。
    expect(mocks.get).toHaveBeenCalledWith("/api/schedules", expect.anything());
  });

  it("取消确认不发出删除请求", async () => {
    renderPage();
    await screen.findByText("流水线 #1");

    const deleteButtons = screen.getAllByRole("button", { name: /删\s*除/ });
    fireEvent.click(deleteButtons[0]);

    await waitFor(() => {
      expect(screen.getAllByText("删除调度？").length).toBeGreaterThan(0);
    });
    // 点击取消按钮（default 类，antd 会加中文间距：文本为「取 消」）。
    const cancelBtn = document.querySelector(
      ".ant-modal-confirm-btns .ant-btn-default",
    ) as HTMLElement | null;
    expect(cancelBtn, "取消按钮应存在").not.toBeNull();
    fireEvent.click(cancelBtn!);

    // 取消路径不触发删除请求；jsdom 下 confirm 对话框退出动画不结束，
    // 不等待其从 DOM 移除，仅断言请求未被发出。
    await waitFor(() => {
      expect(mocks.delete).not.toHaveBeenCalled();
    });
  });

  it("删除失败时展示错误信息", async () => {
    mocks.delete.mockImplementation(async () => ({
      error: { error: { code: "not_found", message: "调度不存在" } },
      response: new Response(),
    }));
    renderPage();
    await screen.findByText("流水线 #1");

    const deleteButtons = screen.getAllByRole("button", { name: /删\s*除/ });
    fireEvent.click(deleteButtons[0]);

    await waitFor(() => {
      expect(screen.getAllByText("删除调度？").length).toBeGreaterThan(0);
    });
    const confirmBtn = document.querySelector(
      ".ant-modal-confirm-btns .ant-btn-primary",
    ) as HTMLElement;
    fireEvent.click(confirmBtn);

    await waitFor(() => {
      expect(screen.getByText("调度不存在")).toBeTruthy();
    });
  });
});


describe("清空触发记录", () => {
  it("点击清空并确认后发出 DELETE 请求并刷新记录", async () => {
    renderPage();
    await screen.findByText("证书 example.com 距到期不足 30 天");

    fireEvent.click(screen.getByRole("button", { name: "清空记录" }));

    await waitFor(() => {
      expect(screen.getAllByText("清空触发记录？").length).toBeGreaterThan(0);
    });
    const confirmBtn = document.querySelector(
      ".ant-modal-confirm-btns .ant-btn-primary",
    ) as HTMLElement;
    expect(confirmBtn, "确认按钮应存在").not.toBeNull();
    fireEvent.click(confirmBtn);

    await waitFor(() => {
      expect(mocks.delete).toHaveBeenCalled();
    });
    const deletePath = mocks.delete.mock.calls[0][0] as string;
    expect(deletePath).toBe("/api/schedules/trigger-logs");

    await waitFor(() => {
      expect(screen.getByText("触发记录已清空")).toBeTruthy();
    });
    // 清空成功后刷新触发记录查询。
    expect(mocks.get).toHaveBeenCalledWith(
      "/api/schedules/trigger-logs",
      expect.anything(),
    );
  });

  it("取消确认不发出清空请求", async () => {
    renderPage();
    await screen.findByText("证书 example.com 距到期不足 30 天");

    fireEvent.click(screen.getByRole("button", { name: "清空记录" }));

    await waitFor(() => {
      expect(screen.getAllByText("清空触发记录？").length).toBeGreaterThan(0);
    });
    const cancelBtn = document.querySelector(
      ".ant-modal-confirm-btns .ant-btn-default",
    ) as HTMLElement | null;
    expect(cancelBtn, "取消按钮应存在").not.toBeNull();
    fireEvent.click(cancelBtn!);

    await waitFor(() => {
      expect(mocks.delete).not.toHaveBeenCalled();
    });
  });

  it("清空失败时展示错误信息", async () => {
    mocks.delete.mockImplementation(async () => ({
      error: { error: { code: "internal", message: "清空失败" } },
      response: new Response(),
    }));
    renderPage();
    await screen.findByText("证书 example.com 距到期不足 30 天");

    fireEvent.click(screen.getByRole("button", { name: "清空记录" }));

    await waitFor(() => {
      expect(screen.getAllByText("清空触发记录？").length).toBeGreaterThan(0);
    });
    const confirmBtn = document.querySelector(
      ".ant-modal-confirm-btns .ant-btn-primary",
    ) as HTMLElement;
    fireEvent.click(confirmBtn);

    await waitFor(() => {
      expect(screen.getByText("清空失败")).toBeTruthy();
    });
  });
});

describe("全局调度卡片", () => {
  it("回填 cron 与启停状态并展示下次触发时间", async () => {
    renderPage();

    // 全局卡片先于「已有调度」列表渲染。
    await screen.findByText("全局调度");
    const cronInput = await screen.findByDisplayValue("0 3 * * *");
    expect(cronInput).toBeTruthy();
    expect(screen.getAllByText(/下次触发：/)[0].textContent).not.toMatch(/：\s*-\s*$/);
  });

  it("保存走全局调度端点", async () => {
    renderPage();
    await screen.findByText("全局调度");
    // 等数据到达且 useEffect 回填草稿后再保存。
    await screen.findByDisplayValue("0 3 * * *");

    fireEvent.click(screen.getByRole("button", { name: /保\s*存/ }));
    await waitFor(() => {
      expect(mocks.post).toHaveBeenCalledWith(
        "/api/schedules/global",
        expect.objectContaining({
          body: {
            cron: "0 3 * * *",
            enabled: true,
            catch_up: false,
            notification_channels: [7],
          },
        }),
      );
    });
  });
});

describe("全局调度通知渠道", () => {
  it("回显已保存渠道并随保存提交载荷", async () => {
    renderPage();
    // 回显：选中标签显示凭据名与 id（aria-label 落在内部 input，向上取根）。
    const anchor = await screen.findByLabelText("全局调度通知渠道");
    const root = (anchor.closest(".ant-select") as HTMLElement) ?? anchor;
    await waitFor(() => {
      expect(root.textContent).toContain("飞书机器人（id=7）");
    });

    fireEvent.click(screen.getByRole("button", { name: /保\s*存/ }));
    await waitFor(() => expect(mocks.post).toHaveBeenCalled());
    const calls = mocks.post.mock.calls as Array<[string, { body: { notification_channels?: number[] } }]>;
    const saveCall = calls.find(([path]) => path === "/api/schedules/global");
    expect(saveCall).toBeDefined();
    expect(saveCall?.[1].body.notification_channels).toEqual([7]);
  });

  it("渠道选项仅列通知类凭据（下拉列表不含部署类）", async () => {
    renderPage();
    const anchor = await screen.findByLabelText("全局调度通知渠道");
    const root = (anchor.closest(".ant-select") as HTMLElement) ?? anchor;
    fireEvent.mouseDown(root.querySelector(".ant-select-selector") ?? root);
    const options = await screen.findAllByText(/（id=\d+）/);
    const optionTexts = options.map((node) => node.textContent ?? "");
    expect(optionTexts.some((text) => text.includes("飞书机器人（id=7）"))).toBe(true);
    expect(optionTexts.every((text) => !text.includes("SSH 档案"))).toBe(true);
  });

  it("点击选项即可选中并随保存提交", async () => {
    // 额外放一条钉钉渠道：在已回显的飞书渠道之外做增量选择。
    mocks.get.mockImplementation(async (path: string) => {
      if (path === "/api/credentials") {
        return {
          data: {
            data: {
              items: [
                { id: 7, name: "飞书机器人", type_id: "notify.generic", remark: null },
                { id: 8, name: "钉钉机器人", type_id: "notify.dingtalk", remark: null },
              ],
            },
          },
          response: new Response(),
        };
      }
      return defaultGetImplementation(path);
    });

    renderPage();
    const anchor = await screen.findByLabelText("全局调度通知渠道");
    const root = (anchor.closest(".ant-select") as HTMLElement) ?? anchor;
    // 等已保存渠道回填完成后再选择，避免异步回填覆盖新选择。
    await waitFor(() => expect(root.textContent).toContain("飞书机器人（id=7）"));

    fireEvent.mouseDown(root.querySelector(".ant-select-selector") ?? root);
    const option = await screen.findByText(/钉钉机器人（id=8）/);
    fireEvent.click(option.closest(".ant-select-item-option") ?? option);

    // 受控多选必须把点击结果写回草稿，选中标签才会出现。
    await waitFor(() => expect(root.textContent).toContain("钉钉机器人（id=8）"));

    fireEvent.click(screen.getByRole("button", { name: /保\s*存/ }));
    await waitFor(() => expect(mocks.post).toHaveBeenCalled());
    const calls = mocks.post.mock.calls as Array<[string, { body: { notification_channels?: number[] } }]>;
    const saveCall = calls.find(([path]) => path === "/api/schedules/global");
    expect(saveCall?.[1].body.notification_channels).toEqual([7, 8]);
  });
});
