import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  ProviderForm,
  type ProviderFormValues,
} from "@/components/providers/forms/ProviderForm";
import { createTestQueryClient } from "../utils/testQueryClient";

const toastMocks = vi.hoisted(() => ({
  error: vi.fn(),
  success: vi.fn(),
  info: vi.fn(),
}));

vi.mock("sonner", () => ({
  toast: toastMocks,
}));

vi.mock("@/components/providers/forms/CodexConfigEditor", () => ({
  default: () => <div data-testid="codex-config-editor" />,
}));

vi.mock("@/components/providers/forms/ProviderAdvancedConfig", () => ({
  ProviderAdvancedConfig: () => <div data-testid="advanced-config" />,
}));

const initialCodexProvider = {
  name: "token-free",
  websiteUrl: "http://token-free.example.com",
  settingsConfig: {
    auth: { OPENAI_API_KEY: "sk-test-key" },
    config:
      'model_provider = "custom"\nmodel = "gpt-5.6-luna"\n\n[model_providers.custom]\nname = "custom"\nwire_api = "responses"\nbase_url = "http://token-free.example.com"\n',
    modelCatalog: {
      models: [
        { model: "gpt-5.6-luna", displayName: "gpt-5.6-luna" },
        { model: "gpt-5.6-sol", displayName: "gpt-5.6-sol" },
      ],
    },
  },
  meta: {
    commonConfigEnabled: true,
    endpointAutoSelect: true,
    apiFormat: "openai_responses" as const,
  },
};

function renderCodexForm(
  onSubmit: (values: ProviderFormValues) => Promise<void> | void,
) {
  const queryClient = createTestQueryClient();
  return render(
    <QueryClientProvider client={queryClient}>
      <ProviderForm
        appId="codex"
        providerId="token-free-id"
        submitLabel="保存"
        initialData={initialCodexProvider}
        onSubmit={onSubmit}
        onCancel={vi.fn()}
      />
    </QueryClientProvider>,
  );
}

describe("CodexFormFields model mapping auto-fill and validation", () => {
  beforeEach(() => {
    toastMocks.error.mockReset();
    toastMocks.success.mockReset();
    toastMocks.info.mockReset();
  });

  it("auto-fills actual request model from display name on newly added rows and preserves them on save", async () => {
    const onSubmit = vi.fn();
    renderCodexForm(onSubmit);

    fireEvent.click(screen.getByRole("button", { name: /添加模型|Add Model/i }));

    const displayInputs = screen.getAllByLabelText(/菜单显示名|Menu Display Name/i);
    const modelInputs = screen.getAllByLabelText(/实际请求模型|Actual Request Model/i);
    expect(displayInputs).toHaveLength(3);

    fireEvent.change(displayInputs[2], { target: { value: "gpt-6.2-sol" } });
    expect((modelInputs[2] as HTMLInputElement).value).toBe("gpt-6.2-sol");

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    const submittedConfig = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(submittedConfig.modelCatalog.models).toEqual([
      { model: "gpt-5.6-luna", displayName: "gpt-5.6-luna" },
      { model: "gpt-5.6-sol", displayName: "gpt-5.6-sol" },
      { model: "gpt-6.2-sol", displayName: "gpt-6.2-sol" },
    ]);
  });

  it("does not overwrite actual request model when renaming display name on an existing row or after manual edit", async () => {
    const onSubmit = vi.fn();
    renderCodexForm(onSubmit);

    // 1. Existing loaded row: changing display name must keep its original model.
    const existingDisplayInputs = screen.getAllByLabelText(
      /菜单显示名|Menu Display Name/i,
    );
    const existingModelInputs = screen.getAllByLabelText(
      /实际请求模型|Actual Request Model/i,
    );
    fireEvent.change(existingDisplayInputs[1], {
      target: { value: "gpt-6.1-sol" },
    });
    expect((existingModelInputs[1] as HTMLInputElement).value).toBe(
      "gpt-5.6-sol",
    );

    // 2. Newly added row: once column 2 is edited manually, later column 1 edits no longer overwrite it.
    fireEvent.click(screen.getByRole("button", { name: /添加模型|Add Model/i }));
    const displayInputs = screen.getAllByLabelText(/菜单显示名|Menu Display Name/i);
    const modelInputs = screen.getAllByLabelText(/实际请求模型|Actual Request Model/i);

    fireEvent.change(displayInputs[2], { target: { value: "gpt-6.3-astra" } });
    expect((modelInputs[2] as HTMLInputElement).value).toBe("gpt-6.3-astra");

    fireEvent.change(modelInputs[2], { target: { value: "upstream-astra-v3" } });
    fireEvent.change(displayInputs[2], {
      target: { value: "GPT 6.3 Astra Alias" },
    });
    expect((modelInputs[2] as HTMLInputElement).value).toBe(
      "upstream-astra-v3",
    );

    fireEvent.click(screen.getByRole("button", { name: "保存" }));
    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    const submittedConfig = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(submittedConfig.modelCatalog.models).toEqual([
      { model: "gpt-5.6-luna", displayName: "gpt-5.6-luna" },
      { model: "gpt-5.6-sol", displayName: "gpt-6.1-sol" },
      { model: "upstream-astra-v3", displayName: "GPT 6.3 Astra Alias" },
    ]);
  });

  it("blocks save with an error toast when a row has display name but empty actual request model", async () => {
    const onSubmit = vi.fn();
    renderCodexForm(onSubmit);

    const modelInputs = screen.getAllByLabelText(/实际请求模型|Actual Request Model/i);
    fireEvent.change(modelInputs[1], { target: { value: "" } });

    expect(modelInputs[1].getAttribute("aria-invalid")).toBe("true");

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(toastMocks.error).toHaveBeenCalledTimes(1));
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("blocks save with an error toast when two rows share the same actual request model", async () => {
    const onSubmit = vi.fn();
    renderCodexForm(onSubmit);

    fireEvent.click(screen.getByRole("button", { name: /添加模型|Add Model/i }));
    const displayInputs = screen.getAllByLabelText(/菜单显示名|Menu Display Name/i);
    const modelInputs = screen.getAllByLabelText(/实际请求模型|Actual Request Model/i);

    fireEvent.change(displayInputs[2], { target: { value: "gpt-5.6-sol" } });
    expect((modelInputs[2] as HTMLInputElement).value).toBe("gpt-5.6-sol");
    expect(modelInputs[1].getAttribute("aria-invalid")).toBe("true");
    expect(modelInputs[2].getAttribute("aria-invalid")).toBe("true");

    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(toastMocks.error).toHaveBeenCalledTimes(1));
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("still allows saving when a newly added row is left completely blank", async () => {
    const onSubmit = vi.fn();
    renderCodexForm(onSubmit);

    fireEvent.click(screen.getByRole("button", { name: /添加模型|Add Model/i }));
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    expect(toastMocks.error).not.toHaveBeenCalled();
    const submittedConfig = JSON.parse(onSubmit.mock.calls[0][0].settingsConfig);
    expect(submittedConfig.modelCatalog.models).toEqual([
      { model: "gpt-5.6-luna", displayName: "gpt-5.6-luna" },
      { model: "gpt-5.6-sol", displayName: "gpt-5.6-sol" },
    ]);
  });
});
