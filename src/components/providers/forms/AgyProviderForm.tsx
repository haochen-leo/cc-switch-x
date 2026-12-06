import { useEffect, useState } from "react";
import { useForm } from "react-hook-form";
import { useTranslation } from "react-i18next";
import { z } from "zod";
import { Button } from "@/components/ui/button";
import { Form } from "@/components/ui/form";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import JsonEditor from "@/components/JsonEditor";
import { useDarkMode } from "@/hooks/useDarkMode";
import type { ProviderFormData } from "@/lib/schemas/provider";
import { BasicFormFields } from "./BasicFormFields";
import { RequestHeadersEditor } from "./RequestHeadersEditor";
import { normalizeRequestHeaders } from "./helpers/requestHeaders";
import type { ProviderFormProps } from "./ProviderForm";

const configSchema = z
  .object({
    env: z
      .object({
        GEMINI_API_KEY: z.string().optional(),
        GOOGLE_GEMINI_BASE_URL: z.string().optional(),
      })
      .passthrough()
      .optional(),
    gateway: z
      .object({
        wireProtocol: z.enum(["genai", "openai"]).optional(),
        models: z.array(z.string()).optional(),
        defaultModel: z.string().optional(),
        customHeaders: z.record(z.string(), z.string()).optional(),
        modelOptions: z
          .record(
            z.string(),
            z
              .object({
                displayName: z.string().optional(),
                maxTokens: z.number().int().positive().optional(),
                maxOutputTokens: z.number().int().positive().optional(),
                supportsImages: z.boolean().optional(),
              })
              .passthrough(),
          )
          .optional(),
      })
      .passthrough()
      .optional(),
  })
  .passthrough();
type Config = z.infer<typeof configSchema>;

export function AgyProviderForm({
  initialData,
  providerId,
  onSubmit,
  onCancel,
  submitLabel,
  showButtons = true,
  onSubmittingChange,
  onSubmitReadyChange,
}: ProviderFormProps) {
  const { t } = useTranslation();
  const isDarkMode = useDarkMode();
  const [official, setOfficial] = useState(
    initialData?.category === "official",
  );
  const [config, setConfig] = useState<Config>(() =>
    configSchema.parse(
      initialData?.settingsConfig ?? {
        env: {},
        gateway: { wireProtocol: "genai", models: [] },
      },
    ),
  );
  const [jsonText, setJsonText] = useState(JSON.stringify(config, null, 2));
  const [jsonValid, setJsonValid] = useState(true);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const form = useForm<ProviderFormData>({
    defaultValues: {
      name: initialData?.name ?? "",
      notes: initialData?.notes ?? "",
      websiteUrl: initialData?.websiteUrl ?? "",
      icon: initialData?.icon ?? "antigravity",
      iconColor: initialData?.iconColor ?? "",
      settingsConfig: jsonText,
    },
  });
  const gateway = config.gateway ?? {};
  const models = gateway.models ?? [];
  const protocol = gateway.wireProtocol ?? "genai";
  const modelError = models.some((id) => {
    const options = gateway.modelOptions?.[id];
    return (
      !id.trim() ||
      (!/gemini|claude|gpt/i.test(id) && !options?.maxTokens) ||
      Boolean(
        options?.maxOutputTokens &&
          (!options.maxTokens ||
            options.maxOutputTokens > options.maxTokens / 2),
      )
    );
  });
  const ready = Boolean(
    form.watch("name").trim() &&
      (official ||
        (jsonValid &&
          config.env?.GEMINI_API_KEY?.trim() &&
          (protocol !== "openai" ||
            config.env?.GOOGLE_GEMINI_BASE_URL?.trim()) &&
          !modelError &&
          new Set(models).size === models.length)),
  );
  useEffect(() => {
    onSubmitReadyChange?.(ready);
  }, [ready, onSubmitReadyChange]);
  const update = (next: Config) => {
    setConfig(next);
    setJsonText(JSON.stringify(next, null, 2));
    setJsonValid(true);
  };
  const updateGateway = (fields: Partial<NonNullable<Config["gateway"]>>) =>
    update({ ...config, gateway: { ...gateway, ...fields } });
  const updateModel = (id: string, field: string, value: unknown) =>
    updateGateway({
      modelOptions: {
        ...gateway.modelOptions,
        [id]: { ...gateway.modelOptions?.[id], [field]: value },
      },
    });
  return (
    <Form {...form}>
      <form
        id="provider-form"
        className="space-y-6"
        onSubmit={form.handleSubmit(async (identity) => {
          if (!ready || busy) return;
          setBusy(true);
          setError("");
          onSubmittingChange?.(true);
          try {
            const headers = normalizeRequestHeaders(
              gateway.customHeaders ?? {},
            );
            await onSubmit({
              ...identity,
              name: identity.name.trim(),
              providerKey: providerId,
              presetCategory: official ? "official" : "custom",
              meta: initialData?.meta,
              settingsConfig: JSON.stringify(
                official
                  ? {}
                  : {
                      ...config,
                      gateway: { ...gateway, customHeaders: headers },
                    },
              ),
            });
          } catch (e) {
            setError(String(e));
          } finally {
            setBusy(false);
            onSubmittingChange?.(false);
          }
        })}
      >
        {error && (
          <p role="alert" className="text-sm text-destructive">
            {error}
          </p>
        )}
        <fieldset disabled={busy} className="space-y-5 min-w-0">
          <BasicFormFields form={form} />
          <div className="space-y-2">
            <Label htmlFor="agy-auth">{t("agy.authMode")}</Label>
            <select
              id="agy-auth"
              className="w-full rounded-md border bg-background p-2"
              value={official ? "official" : "custom"}
              onChange={(e) => setOfficial(e.target.value === "official")}
            >
              <option value="custom">{t("agy.thirdParty")}</option>
              <option value="official">{t("agy.googleLogin")}</option>
            </select>
          </div>
          <p className="text-xs text-muted-foreground">
            {t(official ? "agy.officialHint" : "agy.gatewayHint")}
          </p>
          {!official && (
            <>
              <div className="space-y-2">
                <Label htmlFor="agy-protocol">{t("agy.protocol")}</Label>
                <select
                  id="agy-protocol"
                  className="w-full rounded-md border bg-background p-2"
                  value={protocol}
                  onChange={(e) =>
                    updateGateway({
                      wireProtocol: e.target.value as "genai" | "openai",
                    })
                  }
                >
                  <option value="genai">Gemini Native (genai)</option>
                  <option value="openai">OpenAI Chat Completions</option>
                </select>
              </div>
              <div className="space-y-2">
                <Label htmlFor="agy-url">{t("agy.endpoint")}</Label>
                <Input
                  id="agy-url"
                  value={config.env?.GOOGLE_GEMINI_BASE_URL ?? ""}
                  placeholder="https://generativelanguage.googleapis.com"
                  onChange={(e) =>
                    update({
                      ...config,
                      env: {
                        ...config.env,
                        GOOGLE_GEMINI_BASE_URL: e.target.value,
                      },
                    })
                  }
                />
              </div>
              <div className="space-y-2">
                <Label htmlFor="agy-key">API Key</Label>
                <Input
                  id="agy-key"
                  type="password"
                  autoComplete="off"
                  value={config.env?.GEMINI_API_KEY ?? ""}
                  onChange={(e) =>
                    update({
                      ...config,
                      env: { ...config.env, GEMINI_API_KEY: e.target.value },
                    })
                  }
                />
              </div>
              <RequestHeadersEditor
                headers={gateway.customHeaders ?? {}}
                onHeadersChange={(customHeaders) =>
                  updateGateway({ customHeaders })
                }
              />
              <div className="space-y-3">
                <Label>{t("agy.models")}</Label>
                <p className="text-xs text-muted-foreground">
                  {t("agy.modelHint")}
                </p>
                {models.map((id, index) => (
                  <div key={index} className="space-y-2 rounded-md border p-3">
                    <div className="flex gap-2">
                      <Input
                        aria-label={t("agy.modelId")}
                        value={id}
                        placeholder="deepseek-chat"
                        onChange={(e) => {
                          const next = e.target.value;
                          const ids = models.map((value, i) =>
                            i === index ? next : value,
                          );
                          const options = { ...gateway.modelOptions };
                          if (options[id]) {
                            options[next] = options[id];
                            delete options[id];
                          }
                          updateGateway({
                            models: ids,
                            modelOptions: options,
                            defaultModel:
                              gateway.defaultModel === id
                                ? next
                                : gateway.defaultModel,
                          });
                        }}
                      />
                      <Button
                        type="button"
                        variant="outline"
                        onClick={() => {
                          const ids = models.filter((_, i) => i !== index);
                          const options = { ...gateway.modelOptions };
                          delete options[id];
                          updateGateway({
                            models: ids,
                            modelOptions: options,
                            defaultModel:
                              gateway.defaultModel === id
                                ? ids[0]
                                : gateway.defaultModel,
                          });
                        }}
                      >
                        {t("common.delete")}
                      </Button>
                    </div>
                    <Input
                      aria-label={t("agy.displayName")}
                      placeholder={t("agy.displayName")}
                      value={gateway.modelOptions?.[id]?.displayName ?? ""}
                      onChange={(e) =>
                        updateModel(id, "displayName", e.target.value)
                      }
                    />
                    <div className="grid grid-cols-2 gap-2">
                      <div>
                        <Label>{t("agy.context")}</Label>
                        <Input
                          aria-label={t("agy.context")}
                          type="number"
                          min={1}
                          value={gateway.modelOptions?.[id]?.maxTokens ?? ""}
                          onChange={(e) =>
                            updateModel(
                              id,
                              "maxTokens",
                              e.target.value
                                ? Number(e.target.value)
                                : undefined,
                            )
                          }
                        />
                      </div>
                      <div>
                        <Label>{t("agy.output")}</Label>
                        <Input
                          aria-label={t("agy.output")}
                          type="number"
                          min={1}
                          value={
                            gateway.modelOptions?.[id]?.maxOutputTokens ?? ""
                          }
                          onChange={(e) =>
                            updateModel(
                              id,
                              "maxOutputTokens",
                              e.target.value
                                ? Number(e.target.value)
                                : undefined,
                            )
                          }
                        />
                      </div>
                    </div>
                    <label className="flex gap-2 text-sm">
                      <input
                        type="checkbox"
                        disabled={protocol === "openai"}
                        checked={
                          gateway.modelOptions?.[id]?.supportsImages ?? false
                        }
                        onChange={(e) =>
                          updateModel(id, "supportsImages", e.target.checked)
                        }
                      />
                      {t("agy.images")}
                    </label>
                  </div>
                ))}
                <Button
                  type="button"
                  variant="outline"
                  onClick={() => updateGateway({ models: [...models, ""] })}
                >
                  {t("agy.addModel")}
                </Button>
                {models.length > 0 && (
                  <div className="space-y-2">
                    <Label htmlFor="agy-default">{t("agy.defaultModel")}</Label>
                    <select
                      id="agy-default"
                      className="w-full rounded-md border bg-background p-2"
                      value={gateway.defaultModel ?? models[0]}
                      onChange={(e) =>
                        updateGateway({ defaultModel: e.target.value })
                      }
                    >
                      {models.map((id, index) => (
                        <option key={index} value={id}>
                          {id}
                        </option>
                      ))}
                    </select>
                  </div>
                )}
                {modelError && (
                  <p role="alert" className="text-xs text-destructive">
                    {t("agy.modelValidation")}
                  </p>
                )}
              </div>
              <details
                onToggle={(event) => setAdvancedOpen(event.currentTarget.open)}
              >
                <summary className="cursor-pointer text-sm">
                  {t("agy.advancedJson")}
                </summary>
                {advancedOpen && (
                  <JsonEditor
                    value={jsonText}
                    onChange={(value) => {
                      setJsonText(value);
                      try {
                        setConfig(configSchema.parse(JSON.parse(value)));
                        setJsonValid(true);
                      } catch {
                        setJsonValid(false);
                      }
                    }}
                    darkMode={isDarkMode}
                  />
                )}
                <p className="text-xs text-muted-foreground">
                  {!jsonValid && t("agy.invalidJson")}
                </p>
              </details>
            </>
          )}
        </fieldset>
        {showButtons && (
          <div className="flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={onCancel}>
              {t("common.cancel")}
            </Button>
            <Button type="submit" disabled={!ready || busy}>
              {submitLabel ?? t("common.save")}
            </Button>
          </div>
        )}
      </form>
    </Form>
  );
}
