import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { AgyProviderForm } from "@/components/providers/forms/AgyProviderForm";

const settings = {
  env: {
    GEMINI_API_KEY: "unit-key",
    GOOGLE_GEMINI_BASE_URL: "https://relay.example/v1",
  },
  gateway: {
    wireProtocol: "openai",
    models: ["deepseek-chat"],
    defaultModel: "deepseek-chat",
    modelOptions: {
      "deepseek-chat": {
        maxTokens: 128000,
        maxOutputTokens: 32000,
        supportsThinking: true,
      },
    },
    customHeaders: { "X-Route": "keep" },
  },
  futureField: { preserve: true },
};

describe("Antigravity provider form", () => {
  it("preserves advanced model options while editing native gateway fields", async () => {
    const submit = vi.fn();
    render(
      <AgyProviderForm
        appId="agy"
        providerId="relay"
        initialData={{ name: "Relay", settingsConfig: settings }}
        onSubmit={submit}
        onCancel={() => {}}
        submitLabel="Save"
      />,
    );
    fireEvent.change(screen.getByLabelText("agy.endpoint"), {
      target: { value: "https://new.example" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    const result = submit.mock.calls[0][0];
    expect(result.providerKey).toBe("relay");
    expect(result.presetCategory).toBe("custom");
    expect(JSON.parse(result.settingsConfig)).toEqual({
      ...settings,
      env: { ...settings.env, GOOGLE_GEMINI_BASE_URL: "https://new.example" },
    });
    expect(screen.getByLabelText("API Key")).toHaveAttribute(
      "type",
      "password",
    );
  });

  it("blocks a model whose context is smaller than twice the output limit", () => {
    render(
      <AgyProviderForm
        appId="agy"
        initialData={{ name: "Relay", settingsConfig: settings }}
        onSubmit={async () => {}}
        onCancel={() => {}}
        submitLabel="Save"
      />,
    );
    fireEvent.change(screen.getByLabelText("agy.context"), {
      target: { value: "48000" },
    });
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    expect(screen.getByRole("alert")).toHaveTextContent("agy.modelValidation");
  });

  it("official sign-in submits an explicit official category without gateway credentials", async () => {
    const submit = vi.fn();
    render(
      <AgyProviderForm
        appId="agy"
        initialData={{
          name: "Google",
          category: "official",
          settingsConfig: {},
        }}
        onSubmit={submit}
        onCancel={() => {}}
        submitLabel="Save"
      />,
    );
    expect(screen.queryByLabelText("API Key")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(submit).toHaveBeenCalledOnce());
    expect(submit.mock.calls[0][0].presetCategory).toBe("official");
    expect(JSON.parse(submit.mock.calls[0][0].settingsConfig)).toEqual({});
  });
});
