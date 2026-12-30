import { describe, expect, it } from "vitest";
import {
  ensureCodexChatReasoningDefaults,
  normalizeCodexCatalogModelsForSave,
  validateCodexCatalogModelsForSave,
} from "@/components/providers/forms/ProviderForm";
import { mapCodexCatalogModelForForm } from "@/components/providers/forms/hooks/useCodexConfigState";

describe("ProviderForm Codex catalog helpers", () => {
  it("normalizes catalog rows and removes empty or duplicate models", () => {
    expect(
      normalizeCodexCatalogModelsForSave([
        { model: " deepseek-v4-flash ", displayName: " DeepSeek " },
        { model: "deepseek-v4-flash", displayName: "Duplicate" },
        { model: "", displayName: "Empty" },
        { model: "kimi-k2", contextWindow: "128000 tokens" },
      ]),
    ).toEqual([
      { model: "deepseek-v4-flash", displayName: "DeepSeek" },
      { model: "kimi-k2", contextWindow: 128000 },
    ]);
  });

  it("preserves per-model capability overrides", () => {
    expect(
      normalizeCodexCatalogModelsForSave([
        {
          model: "MiniMax-M3",
          displayName: "MiniMax-M3",
          contextWindow: 1000000,
          supportsParallelToolCalls: true,
          inputModalities: ["text", "image"],
        },
        // false must be preserved (not dropped as falsy); empty modalities dropped.
        {
          model: "mimo-v2.5-pro",
          supportsParallelToolCalls: false,
          inputModalities: [],
        },
      ]),
    ).toEqual([
      {
        model: "MiniMax-M3",
        displayName: "MiniMax-M3",
        contextWindow: 1000000,
        supportsParallelToolCalls: true,
        inputModalities: ["text", "image"],
      },
      { model: "mimo-v2.5-pro", supportsParallelToolCalls: false },
    ]);
  });

  it("defaults Codex Chat reasoning switches and preserves custom parameter names", () => {
    expect(ensureCodexChatReasoningDefaults()).toMatchObject({
      supportsThinking: true,
      supportsEffort: true,
      thinkingParam: "thinking",
      effortParam: "reasoning_effort",
      effortValueMode: "passthrough",
      outputFormat: "auto",
    });

    expect(
      ensureCodexChatReasoningDefaults({
        thinkingParam: "enable_thinking",
        effortParam: "reasoning.effort",
        effortValueMode: "openrouter",
        outputFormat: "reasoning_details",
      }),
    ).toMatchObject({
      supportsThinking: true,
      supportsEffort: true,
      thinkingParam: "enable_thinking",
      effortParam: "reasoning.effort",
      effortValueMode: "openrouter",
      outputFormat: "reasoning_details",
    });
  });

  it("preserves per-model reasoning levels and default level", () => {
    expect(
      normalizeCodexCatalogModelsForSave([
        {
          model: "deepseek-v4-flash",
          displayName: "DeepSeek V4 Flash",
          reasoningLevels: ["none", "low", "medium", "high", "xhigh", "max"],
          defaultReasoningLevel: " xhigh ",
        },
        // empty levels / whitespace default are dropped
        {
          model: "plain-model",
          reasoningLevels: [],
          defaultReasoningLevel: "   ",
        },
      ]),
    ).toEqual([
      {
        model: "deepseek-v4-flash",
        displayName: "DeepSeek V4 Flash",
        reasoningLevels: ["none", "low", "medium", "high", "xhigh", "max"],
        defaultReasoningLevel: "xhigh",
      },
      { model: "plain-model" },
    ]);
  });

  it("round-trips reasoning levels through load and save without loss", () => {
    // load→save 回环：加载映射（mapCodexCatalogModelForForm）与保存归一化
    // （normalizeCodexCatalogModelsForSave）各锁半边时，回环丢字段两边都测不出——
    // 而编辑保存丢表会让依赖逐模型档位的功能（zen 钳制）静默失效且 UI 无可察觉。
    const stored = [
      {
        model: "glm-5.2",
        displayName: "GLM 5.2",
        reasoningLevels: ["high", "max"],
        aliases: ["legacy-glm-id"],
      },
      // 手写/旧数据可能是 snake_case，加载侧兼容后保存侧同样要留住
      { model: "deepseek-v4-flash", reasoning_levels: ["low", "high", "max"] },
      { model: "glm-5.1" }, // toggle 型：无表，全程不得凭空造表
    ];

    const roundTripped = normalizeCodexCatalogModelsForSave(
      stored.map(mapCodexCatalogModelForForm),
    );

    expect(roundTripped).toEqual([
      {
        model: "glm-5.2",
        displayName: "GLM 5.2",
        reasoningLevels: ["high", "max"],
        aliases: ["legacy-glm-id"],
      },
      { model: "deepseek-v4-flash", reasoningLevels: ["low", "high", "max"] },
      { model: "glm-5.1" },
    ]);
  });

  it("trims reasoning level values on save", () => {
    // 手编 JSON 里的 " high " 不得原样落库/发给上游。
    expect(
      normalizeCodexCatalogModelsForSave([
        { model: "glm-5.2", reasoningLevels: [" high ", "max"] },
      ]),
    ).toEqual([{ model: "glm-5.2", reasoningLevels: ["high", "max"] }]);
  });

  it("validates Codex catalog rows before save", () => {
    // Completely empty row is ignored; valid rows pass.
    expect(
      validateCodexCatalogModelsForSave([
        { model: "gpt-5.6-luna", displayName: "gpt-5.6-luna" },
        { model: "", displayName: "" },
        { model: "gpt-5.6-sol", displayName: "gpt-6.1-sol" },
      ]),
    ).toBeNull();

    // Row with displayName filled but model missing is rejected.
    expect(
      validateCodexCatalogModelsForSave([
        { model: "gpt-5.6-luna", displayName: "gpt-5.6-luna" },
        { model: "   ", displayName: "gpt-6.2-sol" },
      ]),
    ).toEqual({
      kind: "missing_model",
      rowIndex: 1,
      displayName: "gpt-6.2-sol",
    });

    // Row with other non-empty field (e.g. contextWindow) but model missing is rejected.
    expect(
      validateCodexCatalogModelsForSave([
        { model: "", displayName: "", contextWindow: "128000" },
      ]),
    ).toEqual({
      kind: "missing_model",
      rowIndex: 0,
      displayName: undefined,
    });

    // Duplicate actual request model is rejected.
    expect(
      validateCodexCatalogModelsForSave([
        { model: "gpt-5.6-sol", displayName: "gpt-6.1-sol" },
        { model: " gpt-5.6-sol ", displayName: "gpt-6.2-sol" },
      ]),
    ).toEqual({
      kind: "duplicate_model",
      rowIndex: 1,
      model: "gpt-5.6-sol",
    });
  });
});
