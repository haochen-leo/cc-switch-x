import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { http, HttpResponse } from "msw";
import i18n from "i18next";
import { ProviderForm } from "@/components/providers/forms/ProviderForm";
import type { CodexChatReasoning } from "@/types";
import zh from "@/i18n/locales/zh.json";
import { createTestQueryClient } from "../utils/testQueryClient";
import { server } from "../msw/server";

const strings = zh.codexConfig.reasoningForwarding;

beforeAll(() => {
  i18n.addResourceBundle("zh", "translation", zh, true, true);
});

beforeEach(() => {
  // Only native account/snippet APIs are stubbed; use the real editor and save logic.
  server.use(
    http.post("http://tauri.local/auth_get_status", () =>
      HttpResponse.json({ authenticated: false, accounts: [] }),
    ),
    http.post("http://tauri.local/get_common_config_snippet", () =>
      HttpResponse.json(null),
    ),
  );
});

function renderProvider(chatReasoning?: CodexChatReasoning) {
  const onSubmit = vi.fn();
  render(
    <QueryClientProvider client={createTestQueryClient()}>
      <ProviderForm
        appId="codex"
        providerId="reasoning-card"
        submitLabel="保存"
        initialData={{
          name: "Custom relay",
          category: "custom",
          settingsConfig: {
            auth: { OPENAI_API_KEY: "sk-test" },
            config:
              'model_provider = "custom"\nmodel = "qwen3.8-max"\n[model_providers.custom]\nbase_url = "https://api.example.com/v1"\nwire_api = "responses"\n',
          },
          meta: { apiFormat: "openai_chat", codexChatReasoning: chatReasoning },
        }}
        onSubmit={onSubmit}
        onCancel={vi.fn()}
      />
    </QueryClientProvider>,
  );
  return onSubmit;
}

const getInfo = () => screen.getByRole("region", { name: strings.title });

describe("ProviderForm reasoning explanation wiring", () => {
  it("uses stored absence instead of editor-injected defaults, and follows name/URL edits", () => {
    renderProvider();
    expect(getInfo()).toHaveTextContent(strings.chatInferred);
    expect(getInfo()).toHaveTextContent(strings.chatSaveNotice);
    expect(getInfo()).not.toHaveTextContent(strings.chatExplicit);

    fireEvent.change(screen.getByLabelText("供应商名称"), {
      target: { value: "百炼 relay" },
    });
    expect(getInfo()).toHaveTextContent(strings.chatBailian);
    expect(getInfo()).toHaveTextContent(strings.bailian);

    fireEvent.change(screen.getByLabelText("供应商名称"), {
      target: { value: "Custom relay" },
    });
    fireEvent.change(screen.getByLabelText("API 请求地址"), {
      target: { value: "https://workspace.maas.aliyuncs.com/v1" },
    });
    expect(getInfo()).toHaveTextContent(strings.chatBailian);
    expect(getInfo()).toHaveTextContent(strings.bailian);
  });

  it("explains the stored explicit configuration before any reasoning edits", () => {
    renderProvider({
      supportsThinking: false,
      supportsEffort: false,
      thinkingParam: "none",
      effortParam: "none",
    });
    expect(getInfo()).toHaveTextContent(strings.chatExplicit);
    expect(getInfo()).toHaveTextContent("思考开关字段：none");
    expect(getInfo()).toHaveTextContent("effort 字段：none");
    expect(getInfo()).toHaveTextContent(strings.chatSaveNotice);
  });

  it("discloses editor defaults while preserving the existing untouched save behavior", async () => {
    const onSubmit = renderProvider();
    expect(getInfo()).toHaveTextContent(strings.chatInferred);
    expect(getInfo()).toHaveTextContent(strings.chatSaveNotice);
    expect(onSubmit).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    expect(onSubmit.mock.calls[0][0].meta.codexChatReasoning).toEqual({
      supportsThinking: true,
      supportsEffort: true,
      thinkingParam: "thinking",
      effortParam: "reasoning_effort",
      effortValueMode: "passthrough",
      outputFormat: "auto",
    });
  });

  it("previews user reasoning changes and leaves the existing save payload unchanged", async () => {
    const onSubmit = renderProvider();
    fireEvent.click(screen.getByRole("switch", { name: "支持思考等级" }));
    expect(getInfo()).toHaveTextContent(strings.chatExplicit);
    expect(getInfo()).toHaveTextContent("effort 字段：none");
    expect(getInfo()).not.toHaveTextContent(strings.chatSaveNotice);

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledOnce());
    const submitted = onSubmit.mock.calls[0][0];
    expect(submitted.meta.codexChatReasoning).toEqual({
      supportsThinking: true,
      supportsEffort: false,
      thinkingParam: "thinking",
      effortParam: "none",
      effortValueMode: undefined,
      outputFormat: "auto",
    });
    expect(submitted.meta).not.toHaveProperty("chatReasoningForInfo");
    expect(submitted.meta).not.toHaveProperty("reasoningForwarding");
    expect(JSON.parse(submitted.settingsConfig)).not.toHaveProperty(
      "reasoningForwarding",
    );
  });
});
