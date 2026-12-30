import { useId } from "react";
import { useTranslation } from "react-i18next";
import type { CodexApiFormat, CodexChatReasoning } from "@/types";

interface CodexReasoningInfoProps {
  apiFormat: CodexApiFormat;
  providerName: string;
  baseUrl: string;
  chatReasoning?: CodexChatReasoning | null;
  showChatSaveNotice?: boolean;
  isAggregateProvider?: boolean;
}

// Keep the host/name rules aligned with codex.rs::is_bailian_provider;
// model names and URL paths do not identify the Bailian outbound boundary.
function isBailianProvider(baseUrl: string, name: string): boolean {
  let host = "";
  try {
    host = new URL(baseUrl).hostname.toLowerCase();
  } catch {
    // Imported cards may have no valid URL; Rust still checks the provider name.
  }
  return (
    host === "dashscope.aliyuncs.com" ||
    host === "dashscope-intl.aliyuncs.com" ||
    host === "maas.aliyuncs.com" ||
    host.endsWith(".maas.aliyuncs.com") ||
    /dashscope|bailian|百炼/i.test(name)
  );
}

export function CodexReasoningInfo({
  apiFormat,
  providerName,
  baseUrl,
  chatReasoning,
  showChatSaveNotice = false,
  isAggregateProvider = false,
}: CodexReasoningInfoProps) {
  const { t } = useTranslation();
  const titleId = useId();
  const bailian = isBailianProvider(baseUrl, providerName);
  const supportsEffort = chatReasoning?.supportsEffort === true;
  const supportsThinking =
    chatReasoning?.supportsThinking === true || supportsEffort;
  const thinkingParam = supportsThinking
    ? (chatReasoning?.thinkingParam ?? "thinking")
    : "none";
  const effortParam = supportsEffort
    ? (chatReasoning?.effortParam ?? "reasoning_effort")
    : "none";
  const effortMode = chatReasoning?.effortValueMode ?? "passthrough";

  return (
    <section
      aria-labelledby={titleId}
      className="space-y-2 rounded-lg border border-border-default bg-muted/30 p-3 text-xs leading-relaxed text-muted-foreground"
    >
      <h3 id={titleId} className="text-sm font-medium text-foreground">
        {t("codexConfig.reasoningForwarding.title")}
      </h3>
      {isAggregateProvider ? (
        <p>{t("codexConfig.reasoningForwarding.aggregate")}</p>
      ) : (
        <>
          {apiFormat === "openai_responses" && (
            <p>{t("codexConfig.reasoningForwarding.responses")}</p>
          )}
          {apiFormat === "openai_chat" && (
            <>
              {chatReasoning != null ? (
                <>
                  <p>{t("codexConfig.reasoningForwarding.chatExplicit")}</p>
                  <p className="break-words font-mono">
                    {t("codexConfig.reasoningForwarding.chatFields", {
                      thinkingParam:
                        thinkingParam === "thinking"
                          ? "thinking.type"
                          : thinkingParam,
                      effortParam,
                      mode: effortMode,
                    })}
                  </p>
                  {supportsEffort && effortParam !== "none" && (
                    <p>
                      {t(`codexConfig.reasoningForwarding.modes.${effortMode}`)}
                    </p>
                  )}
                </>
              ) : (
                <>
                  <p>{t("codexConfig.reasoningForwarding.chatInferred")}</p>
                  {bailian ? (
                    <p>{t("codexConfig.reasoningForwarding.chatBailian")}</p>
                  ) : (
                    <details>
                      <summary className="cursor-pointer text-foreground">
                        {t("codexConfig.reasoningForwarding.chatDefaults")}
                      </summary>
                      <ul className="mt-2 list-disc space-y-1 pl-4">
                        {[
                          "openrouter",
                          "zen",
                          "deepseek",
                          "stepfun",
                          "other",
                        ].map((platform) => (
                          <li key={platform}>
                            {t(
                              `codexConfig.reasoningForwarding.defaults.${platform}`,
                            )}
                          </li>
                        ))}
                      </ul>
                    </details>
                  )}
                </>
              )}
            </>
          )}
          {apiFormat === "openai_chat" && showChatSaveNotice && (
            <p>{t("codexConfig.reasoningForwarding.chatSaveNotice")}</p>
          )}
          {apiFormat === "anthropic" && (
            <>
              <p>{t("codexConfig.reasoningForwarding.anthropicLevels")}</p>
              <p>{t("codexConfig.reasoningForwarding.anthropicTransport")}</p>
            </>
          )}
          {bailian && (
            <div className="space-y-1 border-t border-border-default pt-2">
              <p className="font-medium text-foreground">
                {t("codexConfig.reasoningForwarding.bailian")}
              </p>
              <p>{t("codexConfig.reasoningForwarding.bailianReason")}</p>
            </div>
          )}
          <p>{t("codexConfig.reasoningForwarding.scope")}</p>
        </>
      )}
    </section>
  );
}
