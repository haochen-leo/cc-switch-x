import type { ComponentProps } from "react";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { QueryClientProvider } from "@tanstack/react-query";
import { FormProvider, useForm } from "react-hook-form";
import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import i18n from "i18next";
import { CodexFormFields } from "@/components/providers/forms/CodexFormFields";
import zh from "@/i18n/locales/zh.json";
import { createTestQueryClient } from "../utils/testQueryClient";
import { server } from "../msw/server";

type FieldsProps = ComponentProps<typeof CodexFormFields>;
const strings = zh.codexConfig.reasoningForwarding;

beforeAll(() => {
  i18n.addResourceBundle("zh", "translation", zh, true, true);
});

beforeEach(() => {
  // OAuth widgets need the native API boundary; the form itself is rendered intact.
  server.use(
    http.post("http://tauri.local/auth_get_status", () =>
      HttpResponse.json({ authenticated: false, accounts: [] }),
    ),
  );
});

function makeProps(overrides: Partial<FieldsProps> = {}): FieldsProps {
  return {
    codexApiKey: "",
    onApiKeyChange: vi.fn(),
    category: "custom",
    shouldShowApiKeyLink: false,
    websiteUrl: "",
    shouldShowSpeedTest: false,
    codexBaseUrl: "https://api.example.com/v1",
    onBaseUrlChange: vi.fn(),
    isFullUrl: false,
    onFullUrlChange: vi.fn(),
    isEndpointModalOpen: false,
    onEndpointModalToggle: vi.fn(),
    autoSelect: false,
    onAutoSelectChange: vi.fn(),
    apiFormat: "openai_responses",
    onApiFormatChange: vi.fn(),
    anthropicAuthField: "ANTHROPIC_AUTH_TOKEN",
    onAnthropicAuthFieldChange: vi.fn(),
    impersonateClaudeCode: false,
    onImpersonateClaudeCodeChange: vi.fn(),
    maxOutputTokens: "",
    onMaxOutputTokensChange: vi.fn(),
    promptCacheRouting: "auto",
    onPromptCacheRoutingChange: vi.fn(),
    speedTestEndpoints: [],
    customUserAgent: "",
    onCustomUserAgentChange: vi.fn(),
    localProxyHeadersOverride: "",
    onLocalProxyHeadersOverrideChange: vi.fn(),
    localProxyBodyOverride: "",
    onLocalProxyBodyOverrideChange: vi.fn(),
    ...overrides,
  };
}

function Harness({ props }: { props: FieldsProps }) {
  const form = useForm();
  return (
    <QueryClientProvider client={createTestQueryClient()}>
      <FormProvider {...form}>
        <CodexFormFields {...props} />
      </FormProvider>
    </QueryClientProvider>
  );
}

function renderFields(overrides: Partial<FieldsProps> = {}) {
  const props = makeProps(overrides);
  return { ...render(<Harness props={props} />), props };
}

const getInfo = () => screen.getByRole("region", { name: strings.title });

describe("Codex reasoning forwarding explanation", () => {
  it("shows Responses passthrough outside the advanced collapse, without controls or writes", async () => {
    const onChange = vi.fn();
    renderFields({ onCodexChatReasoningChange: onChange });
    const info = getInfo();
    expect(info).toHaveTextContent(strings.responses);
    expect(info).toHaveTextContent(strings.scope);
    expect(info).not.toHaveTextContent(strings.bailian);
    expect(info.querySelector("input, button, select, textarea")).toBeNull();
    await userEvent.click(screen.getByRole("button", { name: "高级选项" }));
    expect(info).toBeVisible();
    expect(onChange).not.toHaveBeenCalled();
  });

  it.each([
    "passthrough",
    "low_high",
    "deepseek",
    "openrouter",
    "zen",
  ] as const)(
    "shows explicit Chat fields and %s mapping before inference",
    (mode) => {
      renderFields({
        apiFormat: "openai_chat",
        providerName: "百炼 DeepSeek",
        codexChatReasoning: Object.freeze({
          supportsEffort: true,
          thinkingParam: "thinking",
          effortParam: "reasoning.effort",
          effortValueMode: mode,
        }),
      });
      const info = getInfo();
      expect(info).toHaveTextContent(strings.chatExplicit);
      expect(info).toHaveTextContent("thinking.type");
      expect(info).toHaveTextContent("reasoning.effort");
      expect(info).toHaveTextContent(`effortValueMode：${mode}`);
      expect(info).toHaveTextContent(strings.modes[mode]);
      expect(info).not.toHaveTextContent(strings.chatBailian);
      expect(info).toHaveTextContent(strings.bailian);
    },
  );

  it("keeps an explicit empty override distinct from no override", () => {
    renderFields({ apiFormat: "openai_chat", codexChatReasoning: {} });
    expect(getInfo()).toHaveTextContent(strings.chatExplicit);
    expect(getInfo()).toHaveTextContent("思考开关字段：none");
    expect(getInfo()).toHaveTextContent("effort 字段：none");
    expect(getInfo()).not.toHaveTextContent(strings.modes.passthrough);
  });

  it("shows enable_thinking + reasoning_effort + passthrough for unconfigured Bailian Chat", () => {
    renderFields({
      apiFormat: "openai_chat",
      codexBaseUrl: "https://dashscope.aliyuncs.com/compatible-mode/v1",
      codexModel: "deepseek-v4.1",
    });
    expect(getInfo()).toHaveTextContent(strings.chatInferred);
    expect(getInfo()).toHaveTextContent(strings.chatBailian);
    expect(getInfo()).not.toHaveTextContent(strings.chatExplicit);
  });

  it("explains platform priority and common Chat defaults on demand", async () => {
    renderFields({
      apiFormat: "openai_chat",
      codexBaseUrl: "https://openrouter.ai/api/v1",
      codexModel: "deepseek/deepseek-v4.1",
    });
    expect(getInfo()).toHaveTextContent(strings.chatInferred);
    const details = getInfo().querySelector("details")!;
    expect(details).not.toHaveAttribute("open");
    await userEvent.click(within(getInfo()).getByText(strings.chatDefaults));
    expect(details).toHaveAttribute("open");
    for (const explanation of Object.values(strings.defaults)) {
      expect(getInfo()).toHaveTextContent(explanation);
    }
    expect(getInfo()).not.toHaveTextContent(strings.bailian);
  });

  it.each(["openai_responses", "openai_chat", "anthropic"] as const)(
    "shows the Bailian boundary and model rationale for %s",
    (apiFormat) => {
      renderFields({ apiFormat, providerName: "百炼" });
      expect(getInfo()).toHaveTextContent(strings.bailian);
      expect(getInfo()).toHaveTextContent(strings.bailianReason);
    },
  );

  it("explains all Anthropic level groups and both strict/adaptive and lenient transports", () => {
    renderFields({ apiFormat: "anthropic" });
    expect(getInfo()).toHaveTextContent(strings.anthropicLevels);
    expect(getInfo()).toHaveTextContent(strings.anthropicTransport);
    expect(getInfo()).not.toHaveTextContent(strings.responses);
    expect(getInfo()).not.toHaveTextContent(strings.bailian);
  });

  it.each([
    "https://dashscope.aliyuncs.com/compatible-mode/v1",
    "https://DASHSCOPE-INTL.ALIYUNCS.COM/api/v1",
    "https://maas.aliyuncs.com/v1",
    "https://workspace.cn-beijing.maas.aliyuncs.com:8443/v1/messages",
    "https://a.b.maas.aliyuncs.com/v1",
  ])("identifies the Bailian host %s", (codexBaseUrl) => {
    renderFields({ codexBaseUrl });
    expect(getInfo()).toHaveTextContent(strings.bailian);
  });

  it.each(["百炼备用", "My DaShScOpE relay", "BAILIAN gateway"])(
    "identifies Bailian by provider name %s even with an invalid URL",
    (providerName) => {
      renderFields({ providerName, codexBaseUrl: "invalid-url" });
      expect(getInfo()).toHaveTextContent(strings.bailian);
    },
  );

  it.each([
    "https://api.openai.com/v1",
    "https://dashscope.aliyuncs.com.evil.example/v1",
    "https://fake-maas.aliyuncs.com/v1",
    "https://workspace.dashscope.aliyuncs.com/v1",
    "https://example.com/dashscope.aliyuncs.com/v1",
    "https://dashscope.aliyuncs.com@api.example.com/v1",
    "invalid-url",
  ])("does not classify %s or a Qwen model as Bailian", (codexBaseUrl) => {
    renderFields({ codexBaseUrl, codexModel: "qwen3.8-max" });
    expect(getInfo()).not.toHaveTextContent(strings.bailian);
  });

  it.each(["openai_responses", "openai_chat", "anthropic"] as const)(
    "isolates GrokBuild %s from Codex rules even when Bailian matches",
    (apiFormat) => {
      renderFields({
        appId: "grokbuild",
        apiFormat,
        providerName: "百炼",
        codexBaseUrl: "https://dashscope.aliyuncs.com/v1",
      });
      expect(screen.queryByRole("region", { name: strings.title })).toBeNull();
    },
  );

  it("shows native Responses for official OAuth even when protocol controls are hidden", () => {
    renderFields({
      category: "official",
      isCodexOauthPreset: true,
      apiFormat: "openai_chat",
    });
    expect(getInfo()).toHaveTextContent(strings.responses);
    expect(screen.queryByRole("button", { name: "高级选项" })).toBeNull();
  });

  it("shows native Responses for managed xAI OAuth", () => {
    renderFields({ isXaiOauthPreset: true, apiFormat: "openai_chat" });
    expect(getInfo()).toHaveTextContent(strings.responses);
    expect(getInfo()).not.toHaveTextContent(strings.chatInferred);
  });

  it("uses the source-provider explanation for aggregation without classifying the aggregate card", () => {
    renderFields({ isAggregateProvider: true, providerName: "百炼聚合" });
    expect(getInfo()).toHaveTextContent(strings.aggregate);
    expect(getInfo()).not.toHaveTextContent(strings.responses);
    expect(getInfo()).not.toHaveTextContent(strings.bailian);
  });

  it("updates the explanation when the form name, URL and protocol change", () => {
    const { rerender, props } = renderFields();
    rerender(
      <Harness
        props={{ ...props, providerName: "BaIlIaN", apiFormat: "anthropic" }}
      />,
    );
    expect(getInfo()).toHaveTextContent(strings.bailian);
    expect(getInfo()).toHaveTextContent(strings.anthropicLevels);
    rerender(<Harness props={{ ...props, apiFormat: "openai_chat" }} />);
    expect(getInfo()).not.toHaveTextContent(strings.bailian);
    expect(getInfo()).toHaveTextContent(strings.chatInferred);
  });
});
