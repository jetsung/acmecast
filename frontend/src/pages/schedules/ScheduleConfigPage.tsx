import { useQuery, useQueryClient } from "@tanstack/react-query";
import { App, Button, Card, Form, Input, Modal, Select, Space, Switch, Table, Tag, Tooltip, Typography } from "antd";
import { CronExpressionParser } from "cron-parser";
import { useEffect, useMemo, useState } from "react";
import { useNavigate } from "react-router";
import type { components } from "@/api/schema";
import { client } from "@/api/client";
import { formatTime, unwrapData } from "@/api/helpers";
import { PageHeader } from "@/components/PageHeader";

type ScheduleRow = components["schemas"]["ScheduleResponse"];
type TriggerLogRow = components["schemas"]["TriggerLogResponse"];
type PipelineSummary = components["schemas"]["PipelineSummaryResponse"];
type GlobalScheduleRow = components["schemas"]["GlobalScheduleResponse"] & {
  // 序列结束汇总通知的渠道（gen-api 后 schema 自带；交叉类型兜底旧产物）。
  notification_channels?: number[];
};

/** 通知渠道多选选项（与流水线编辑页同口径：仅通知类凭据，标签附渠道类型）。 */
type NotificationChannelOption = {
  value: number;
  label: string;
  channelType: string;
};

const NOTIFY_TYPE_IDS: Record<string, true> = {
  "notify.feishu": true,
  "notify.dingtalk": true,
  "notify.generic": true,
  "notify.email": true,
};

const TRIGGER_SOURCE_LABEL: Record<string, { label: string; color: string }> = {
  manual: { label: "手动", color: "blue" },
  cron: { label: "定时", color: "purple" },
  renewal: { label: "续期", color: "cyan" },
  global: { label: "全局", color: "geekblue" },
};

/** cron 前置校验（3.3）：无法解析时给出提示；能解析则预览下一次触发。 */
function cronPreview(expr: string, timezone?: string): { error?: string; next?: string } {
  if (!expr.trim()) return {};
  // 与后端共用同一时区语义：响应携带生效时区；未拿到时回退浏览器本地时区。
  const tz = timezone || Intl.DateTimeFormat().resolvedOptions().timeZone;
  try {
    const parse = (CronExpressionParser as unknown as {
      parse: (expression: string, options?: { tz?: string }) => { next(): Date };
    }).parse;
    const next = parse(expr, { tz }).next();
    return { next: next.toLocaleString("zh-CN", { hour12: false }) };
  } catch (error) {
    return { error: error instanceof Error ? error.message : "表达式无法解析" };
  }
}

/**
 * 全局调度卡片（global-schedule spec）：单例 cron 配置，到点按流水线 ID
 * 升序串行运行全部启用的流水线。草稿态直接在卡片上编辑，保存走全局端点。
 */
function GlobalScheduleCard({ onSaved }: { onSaved: () => void }) {
  const { message } = App.useApp();
  const [saving, setSaving] = useState(false);
  const [cron, setCron] = useState("");
  const [enabled, setEnabled] = useState(false);
  const [catchUp, setCatchUp] = useState(false);
  const [channels, setChannels] = useState<number[]>([]);

  const { data: globalSchedule } = useQuery({
    queryKey: ["global-schedule"],
    queryFn: async () => {
      const result = await client.GET("/api/schedules/global", {});
      return unwrapData<GlobalScheduleRow>(result);
    },
  });

  // 通知渠道选项：与流水线编辑页同口径（仅通知类凭据，标签附渠道类型）。
  const { data: credentials } = useQuery({
    queryKey: ["credentials"],
    queryFn: async () => {
      const result = await client.GET("/api/credentials", {
        params: { query: { page: 1, page_size: 100 } },
      });
      return unwrapData<{ items: components["schemas"]["CredentialResponse"][] }>(result);
    },
  });
  const { data: credentialTypes } = useQuery({
    queryKey: ["credential-types"],
    queryFn: async () => {
      const result = await client.GET("/api/credential-types", { cache: "no-store" });
      return unwrapData<Array<{ type_id: string; display_name: string }>>(result);
    },
  });
  const channelOptions = useMemo<NotificationChannelOption[]>(() => {
    // 防御非数组响应（测试兜底 mock 或异常响应）：按空列表降级。
    const types = Array.isArray(credentialTypes) ? credentialTypes : [];
    const displayNames = new Map(types.map((type) => [type.type_id, type.display_name]));
    return (credentials?.items ?? [])
      .filter((credential) => NOTIFY_TYPE_IDS[credential.type_id])
      .map((credential) => ({
        value: credential.id,
        label: `${credential.name}（id=${credential.id}）`,
        channelType: displayNames.get(credential.type_id) ?? credential.type_id,
      }));
  }, [credentials, credentialTypes]);

  // 数据到达后回填草稿（保存刷新后草稿重置为已保存值，编辑弹窗同口径）。
  useEffect(() => {
    if (globalSchedule) {
      setCron(globalSchedule.cron ?? "");
      setEnabled(globalSchedule.enabled);
      setCatchUp(globalSchedule.catch_up);
      setChannels(globalSchedule.notification_channels ?? []);
    }
  }, [globalSchedule]);

  const preview = cron.trim() ? cronPreview(cron, globalSchedule?.timezone) : null;

  const save = async () => {
    setSaving(true);
    try {
      const result = await client.POST("/api/schedules/global", {
        body: { cron: cron.trim() || null, enabled, catch_up: catchUp, notification_channels: channels },
      });
      if (result.error !== undefined) {
        const errorBody = result.error as { error?: { message?: string } };
        message.error(errorBody?.error?.message ?? "保存失败");
        return;
      }
      message.success("全局调度已保存");
      onSaved();
    } finally {
      setSaving(false);
    }
  };

  return (
    <Card
      size="small"
      title="全局调度"
      extra={
        <Switch
          size="small"
          checked={enabled}
          checkedChildren="启用"
          unCheckedChildren="停用"
          aria-label="全局调度启停开关"
          onChange={(checked) => setEnabled(checked)}
        />
      }
      style={{ marginBottom: 24 }}
    >
      <Space direction="vertical" style={{ width: "100%" }}>
        <Typography.Text type="secondary">
          到点后按流水线 ID 升序串行运行全部启用的流水线（前一条跑完才开始下一条）；停用的流水线与运行中的流水线会被跳过，成员失败不中断序列。
        </Typography.Text>
        <Space wrap>
          <Input
            style={{ width: 280 }}
            placeholder="cron 表达式（分 时 日 月 周）"
            value={cron}
            onChange={(event) => setCron(event.target.value)}
            aria-label="全局调度 cron"
          />
          <Switch
            checked={catchUp}
            checkedChildren="补跑"
            unCheckedChildren="跳过"
            aria-label="全局调度停机补跑开关"
            onChange={(checked) => setCatchUp(checked)}
          />
          <Select
            mode="multiple"
            allowClear
            style={{ minWidth: 320 }}
            placeholder="通知渠道（序列结束汇总，通知类凭据）"
            value={channels}
            onChange={(values) => setChannels(values)}
            options={channelOptions}
            aria-label="全局调度通知渠道"
            optionRender={(option) => `${option.label}— ${option.data.channelType}`}
          />
          <Button type="primary" loading={saving} onClick={() => void save()}>
            保存
          </Button>
        </Space>
        <Space wrap>
          <Typography.Text type="secondary">
            下次触发：{formatTime(globalSchedule?.next_trigger_at ?? null)}
          </Typography.Text>
          <Typography.Text type="secondary">
            上次触发：{formatTime(globalSchedule?.last_triggered_at ?? null)}
          </Typography.Text>
        </Space>
        {preview?.error && <Typography.Text type="danger">{preview.error}</Typography.Text>}
        {preview?.next && (
          <Typography.Text type="secondary">
            下次触发时刻（时区 {globalSchedule?.timezone ?? "本地"}）：{preview.next}
          </Typography.Text>
        )}
      </Space>
    </Card>
  );
}

/** 调度配置页（3.3）：按流水线新建/编辑调度，并查看运行态与触发记录。 */
export function ScheduleConfigPage() {
  const { message } = App.useApp();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [editorOpen, setEditorOpen] = useState(false);
  const [editingSchedule, setEditingSchedule] = useState<ScheduleRow | null>(null);
  const [triggerPage, setTriggerPage] = useState(1);
  const [triggerPageSize, setTriggerPageSize] = useState(10);
  const [triggerPipelineFilter, setTriggerPipelineFilter] = useState<number | null>(null);

  const { data: schedules } = useQuery({
    queryKey: ["schedules"],
    queryFn: async () => {
      const result = await client.GET("/api/schedules", {});
      return unwrapData<ScheduleRow[]>(result);
    },
  });

  const { data: pipelines } = useQuery({
    queryKey: ["pipelines", 1],
    queryFn: async () => {
      const result = await client.GET("/api/pipelines", {
        params: { query: { page: 1, page_size: 100 } },
      });
      return unwrapData<{ items: PipelineSummary[] }>(result);
    },
  });

  const { data: triggerLogs } = useQuery({
    queryKey: ["trigger-logs", triggerPage, triggerPageSize, triggerPipelineFilter],
    queryFn: async () => {
      const result = await client.GET("/api/schedules/trigger-logs", {
        params: {
          query: {
            page: triggerPage,
            page_size: triggerPageSize,
            ...(triggerPipelineFilter !== null ? { pipeline_id: triggerPipelineFilter } : {}),
          },
        },
      });
      return unwrapData<{
        items: TriggerLogRow[];
        total: number;
        page: number;
        page_size: number;
      }>(result);
    },
  });

  /** 流水线 id→name 映射：供悬浮名称与可点击跳转判定复用。 */
  const pipelinesMap = new Map<number, string>();
  for (const item of pipelines?.items ?? []) pipelinesMap.set(item.id, item.name);

  /** 已有调度卡片头部的流水线编号：存在时可点击跳转，已删除时纯文本提示。 */
  const renderPipelineBadge = (pipelineId: number) => {
    const name = pipelinesMap.get(pipelineId);
    if (name === undefined) {
      return (
        <Typography.Text strong title="流水线已删除">
          流水线 #{pipelineId}（已删除/未知流水线）
        </Typography.Text>
      );
    }
    return (
      <Tooltip title={name}>
        <Typography.Text
          strong
          onClick={() => navigate(`/pipelines/${pipelineId}`)}
          style={{ cursor: "pointer" }}
        >
          流水线 #{pipelineId}
        </Typography.Text>
      </Tooltip>
    );
  };

  /** 触发记录表“流水线”列：悬浮显示名称，缺失时降级占位。 */
  const renderTriggerPipeline = (pipelineId: number) => {
    const name = pipelinesMap.get(pipelineId);
    return (
      <Tooltip title={name ?? "已删除/未知流水线"}>
        <span>#{pipelineId}</span>
      </Tooltip>
    );
  };

  const openEditor = (schedule: ScheduleRow | null) => {
    setEditingSchedule(schedule);
    setEditorOpen(true);
  };

  const closeEditor = () => {
    setEditorOpen(false);
  };

  const handleSaved = async () => {
    setEditorOpen(false);
    await queryClient.invalidateQueries({ queryKey: ["schedules"] });
  };

  /** 删除调度：二次确认后 DELETE，成功刷新调度列表与触发记录。 */
  const confirmDelete = (schedule: ScheduleRow) => {
    Modal.confirm({
      title: "删除调度？",
      content: `流水线 #${schedule.pipeline_id} 的调度删除后无法恢复，关联的触发记录将一并清理。`,
      okButtonProps: { danger: true },
      okText: "删除",
      cancelText: "取消",
      onOk: async () => {
        const result = await client.DELETE(`/api/schedules/${schedule.pipeline_id}`, {
          params: { path: { pipeline_id: schedule.pipeline_id } },
        });
        if (result.error !== undefined) {
          const errorBody = result.error as { error?: { message?: string } };
          message.error(errorBody?.error?.message ?? "删除失败");
          return;
        }
        message.success("调度已删除");
        await queryClient.invalidateQueries({ queryKey: ["schedules"] });
        await queryClient.invalidateQueries({ queryKey: ["trigger-logs"] });
      },
    });
  };
  /** 快捷启停：以该行当前字段整体保存、仅翻转 enabled（保存即 upsert 覆盖）。 */
  const toggleEnabled = async (schedule: ScheduleRow, enabled: boolean) => {
    const result = await client.POST("/api/schedules", {
      body: {
        pipeline_id: schedule.pipeline_id,
        cron: schedule.cron,
        enabled,
        catch_up: schedule.catch_up,
        renewal_domains: schedule.renewal_domains ?? null,
      },
    });
    if (result.error !== undefined) {
      const errorBody = result.error as { error?: { message?: string } };
      message.error(errorBody?.error?.message ?? "操作失败");
      await queryClient.invalidateQueries({ queryKey: ["schedules"] });
      return;
    }
    message.success(enabled ? "调度已启用" : "调度已停用");
    await queryClient.invalidateQueries({ queryKey: ["schedules"] });
  };

  /** 清空触发记录：二次确认后 DELETE，成功刷新当前查询。 */
  const confirmClearLogs = () => {
    Modal.confirm({
      title: "清空触发记录？",
      content: "全部调度触发记录将被删除且无法恢复。",
      okButtonProps: { danger: true },
      okText: "清空",
      cancelText: "取消",
      onOk: async () => {
        const result = await client.DELETE("/api/schedules/trigger-logs");
        // 该端点只声明了 200：类型层没有错误分支；运行时仍可能拿到
        // 网关/代理错误体，统一按 message 降级展示。
        const maybeError = result as unknown as { error?: { error?: { message?: string } } };
        if (maybeError.error !== undefined) {
          message.error(maybeError.error?.error?.message ?? "清空失败");
          return;
        }
        message.success("触发记录已清空");
        setTriggerPage(1);
        await queryClient.invalidateQueries({ queryKey: ["trigger-logs"] });
      },
    });
  };

  return (
    <div>
      <PageHeader
        title="调度配置"
        description="按 cron 或证书到期扫描自动触发流水线"
        extra={
          <Button type="primary" onClick={() => openEditor(null)}>
            新建调度
          </Button>
        }
      />

      <GlobalScheduleCard
        onSaved={() => void queryClient.invalidateQueries({ queryKey: ["global-schedule"] })}
      />

      <Typography.Title level={5}>已有调度</Typography.Title>
      {schedules?.length ? (
        <Space direction="vertical" style={{ width: "100%", marginBottom: 24 }}>
          {schedules.map((schedule) => (
            <Card key={schedule.pipeline_id} size="small">
              <Space wrap>
                {renderPipelineBadge(schedule.pipeline_id)}
                <Tag color={schedule.enabled ? "processing" : "default"}>
                  {schedule.enabled ? "启用" : "停用"}
                </Tag>
                {schedule.cron && <Tag>cron: {schedule.cron}</Tag>}
                {schedule.catch_up && <Tag color="warning">停机补跑</Tag>}
                {schedule.renewal_domains?.map((domain) => (
                  <Tag key={domain} color="cyan">
                    续期: {domain}
                  </Tag>
                ))}
                <Typography.Text type="secondary">
                  下次触发：{formatTime(schedule.next_trigger_at)}
                </Typography.Text>
                <Typography.Text type="secondary">
                  上次触发：{formatTime(schedule.last_triggered_at)}
                </Typography.Text>
                <Switch
                  size="small"
                  checked={schedule.enabled}
                  checkedChildren="启用"
                  unCheckedChildren="停用"
                  aria-label={`流水线 ${schedule.pipeline_id} 的调度启停开关`}
                  onChange={(checked) => void toggleEnabled(schedule, checked)}
                />
                <Button size="small" onClick={() => openEditor(schedule)}>
                  编辑
                </Button>
                <Button size="small" danger onClick={() => confirmDelete(schedule)}>
                  删除
                </Button>
                <Typography.Text type="secondary">
                  更新于 {formatTime(schedule.updated_at)}
                </Typography.Text>
              </Space>
            </Card>
          ))}
        </Space>
      ) : (
        <Typography.Text type="secondary" style={{ display: "block", marginBottom: 24 }}>
          暂无调度配置
        </Typography.Text>
      )}

      <Typography.Title level={5}>触发记录</Typography.Title>
      <Card
        size="small"
        title="调度触发的审计记录（每次真实启动一条）"
        extra={
          <Button size="small" danger onClick={confirmClearLogs} disabled={(triggerLogs?.total ?? 0) === 0}>
            清空记录
          </Button>
        }
      >
        <Space style={{ marginBottom: 12 }} wrap>
          <Select
            style={{ width: 240 }}
            allowClear
            placeholder="按流水线过滤"
            value={triggerPipelineFilter ?? undefined}
            onChange={(value) => {
              setTriggerPipelineFilter(value ?? null);
              setTriggerPage(1);
            }}
            options={(schedules ?? []).map((schedule) => ({
              value: schedule.pipeline_id,
              label: `流水线 #${schedule.pipeline_id}`,
            }))}
          />
        </Space>
        <Table<TriggerLogRow>
          size="small"
          rowKey="id"
          loading={triggerLogs === undefined}
          dataSource={triggerLogs?.items ?? []}
          locale={{ emptyText: "暂无触发记录" }}
          // 显式 fixed 布局：antd v6 的 scroll.x 不再隐式启用，auto 布局下列宽
          // 会被长内容重新分配，窄列（来源等）被压成竖排折行。
          tableLayout="fixed"
          scroll={{ x: 980 }}
          pagination={{
            current: triggerLogs?.page ?? triggerPage,
            pageSize: triggerPageSize,
            total: triggerLogs?.total ?? 0,
            onChange: (newPage, newPageSize) => {
              if (newPageSize !== triggerPageSize) {
                setTriggerPage(1);
                setTriggerPageSize(newPageSize);
              } else {
                setTriggerPage(newPage);
              }
            },
            showSizeChanger: true,
            pageSizeOptions: [10, 15, 20, 50, 100],
          }}
          columns={[
            {
              title: "触发时间",
              dataIndex: "triggered_at",
              width: 200,
              render: (value: string) => formatTime(value),
            },
            {
              title: "流水线",
              dataIndex: "pipeline_id",
              width: 110,
              render: (value: number) => renderTriggerPipeline(value),
            },
            {
              title: "来源",
              dataIndex: "source",
              width: 110,
              render: (value: string) => {
                const meta = TRIGGER_SOURCE_LABEL[value] ?? { label: value, color: "default" };
                return <Tag color={meta.color}>{meta.label}</Tag>;
              },
            },
            {
              title: "说明",
              dataIndex: "detail",
              width: 260,
              render: (value: string | null | undefined) =>
                value && value.trim() !== "" ? (
                  <Typography.Text ellipsis={{ tooltip: value }} style={{ maxWidth: "100%" }}>
                    {value}
                  </Typography.Text>
                ) : (
                  <Typography.Text type="secondary">—</Typography.Text>
                ),
            },
          ]}
        />
      </Card>

      <ScheduleEditorModal
        open={editorOpen}
        editingSchedule={editingSchedule}
        pipelines={pipelines?.items ?? []}
        onClose={closeEditor}
        onSaved={handleSaved}
      />
    </div>
  );
}

function ScheduleEditorModal({
  open,
  editingSchedule,
  pipelines,
  onClose,
  onSaved,
}: {
  open: boolean;
  editingSchedule: ScheduleRow | null;
  pipelines: PipelineSummary[];
  onClose: () => void;
  onSaved: () => void;
}) {
  const { message } = App.useApp();
  const [form] = Form.useForm();
  const [saving, setSaving] = useState(false);

  // 与后端共用同一时区语义：cron 预览按生效时区解析（全局调度响应携带）。
  const { data: globalSchedule } = useQuery({
    queryKey: ["global-schedule"],
    queryFn: async () => {
      const result = await client.GET("/api/schedules/global", {});
      return unwrapData<GlobalScheduleRow>(result);
    },
  });

  const cronValue = Form.useWatch("cron", form);
  const enabledValue = Form.useWatch("enabled", form);
  const preview = cronPreview(cronValue ?? "", globalSchedule?.timezone);

  useEffect(() => {
    if (!open) return;
    if (editingSchedule) {
      form.setFieldsValue({
        pipeline_id: editingSchedule.pipeline_id,
        cron: editingSchedule.cron ?? undefined,
        enabled: editingSchedule.enabled,
        catch_up: editingSchedule.catch_up,
        renewal_domains: editingSchedule.renewal_domains ?? [],
      });
    } else {
      form.resetFields();
    }
  }, [open, editingSchedule, form]);

  const onSave = async (values: {
    pipeline_id: number;
    cron?: string;
    enabled: boolean;
    catch_up: boolean;
    renewal_domains?: string[];
  }) => {
    if (values.enabled && !values.cron?.trim() && !values.renewal_domains?.length) {
      message.error("启用的调度必须至少配置 cron 或续期域名集合之一");
      return;
    }
    setSaving(true);
    try {
      const result = await client.POST("/api/schedules", {
        body: {
          pipeline_id: values.pipeline_id,
          cron: values.cron || null,
          enabled: values.enabled,
          catch_up: values.catch_up,
          renewal_domains: values.renewal_domains?.length ? values.renewal_domains : null,
        },
      });
      if (result.error !== undefined) {
        const errorBody = result.error as { error?: { message?: string } };
        message.error(errorBody?.error?.message ?? "保存失败");
        return;
      }
      message.success("调度已保存");
      await onSaved();
    } finally {
      setSaving(false);
    }
  };

  return (
    <Modal
      open={open}
      title={editingSchedule === null ? "新建调度" : `编辑流水线 #${editingSchedule.pipeline_id} 的调度`}
      onCancel={onClose}
      onOk={() => form.submit()}
      okText="保存调度"
      cancelText="取消"
      confirmLoading={saving}
      destroyOnHidden
      width="min(640px, 96vw)"
    >
      <Form form={form} layout="vertical" onFinish={onSave} initialValues={{ enabled: true, catch_up: false }}>
        <Form.Item
          name="pipeline_id"
          label="流水线"
          rules={[{ required: true, message: "请选择流水线" }]}
        >
          <Select
            placeholder="选择流水线"
            disabled={editingSchedule !== null}
            options={pipelines.map((item) => ({
              value: item.id,
              label: item.name,
            }))}
          />
        </Form.Item>
        <Form.Item name="cron" label="cron 表达式（留空则不按定时触发）">
          <Input placeholder="0 3 * * *" />
        </Form.Item>
        {preview.error && (
          <Typography.Text type="danger">cron 错误：{preview.error}</Typography.Text>
        )}
        {preview.next && (
          <Typography.Text type="secondary" style={{ display: "block", marginBottom: 8 }}>
            下一次触发（时区 {globalSchedule?.timezone ?? "本地"}）：{preview.next}
          </Typography.Text>
        )}
        <Space size={24} wrap>
          <Form.Item name="enabled" label="启用" valuePropName="checked">
            <Switch />
          </Form.Item>
          <Form.Item name="catch_up" label="停机补跑" valuePropName="checked">
            <Switch />
          </Form.Item>
        </Space>
        <Form.Item
          name="renewal_domains"
          label="续期域名集合（非必填；留空则不参与证书到期自动续期）"
          extra="证书剩余有效期不足 30 天进入续期窗口后，域名命中任一条即触发本流水线；扫描每小时一次。"
        >
          <Select mode="tags" open={false} placeholder="例如 example.com" tokenSeparators={[","]} />
        </Form.Item>
        {enabledValue && !preview.next && (
          <Typography.Text type="warning" style={{ display: "block", marginBottom: 8 }}>
            未填写 cron：该调度仅按证书到期扫描触发；若续期域名集合也留空则不会被保存。
          </Typography.Text>
        )}
      </Form>
    </Modal>
  );
}
