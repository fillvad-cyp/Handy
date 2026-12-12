import React, { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Check, Copy, RefreshCw } from "lucide-react";
import {
  commands,
  type LanServerStatus,
  type RemoteConnectionStatus,
} from "@/bindings";
import { useSettings } from "../../hooks/useSettings";
import { SettingsGroup } from "../ui/SettingsGroup";
import { SettingContainer } from "../ui/SettingContainer";
import { ToggleSwitch } from "../ui/ToggleSwitch";
import { Input } from "../ui/Input";
import { Button } from "../ui/Button";
import { Alert } from "../ui/Alert";

export const LanTranscriptionSettings: React.FC = () => {
  const { t } = useTranslation();
  const { getSetting, updateSetting, isUpdating } = useSettings();

  const remoteEnabled = getSetting("remote_transcription_enabled") ?? false;
  const savedRemoteUrl = getSetting("remote_transcription_url") ?? "";
  const savedRemoteKey = getSetting("remote_transcription_api_key") ?? "";
  const savedRemoteModel = getSetting("remote_transcription_model") ?? "";
  const fallbackLocal =
    getSetting("remote_transcription_fallback_local") ?? false;

  const serverEnabled = getSetting("lan_server_enabled") ?? false;
  const savedServerPort = getSetting("lan_server_port") ?? 8787;
  const savedServerKey = getSetting("lan_server_api_key") ?? "";

  const [remoteUrl, setRemoteUrl] = useState(savedRemoteUrl);
  const [remoteKey, setRemoteKey] = useState(savedRemoteKey);
  const [remoteModel, setRemoteModel] = useState(savedRemoteModel);
  const [serverPort, setServerPort] = useState(String(savedServerPort));
  const [serverKey, setServerKey] = useState(savedServerKey);

  const [testing, setTesting] = useState(false);
  const [testStatus, setTestStatus] = useState<RemoteConnectionStatus | null>(
    null,
  );
  const [serverStatus, setServerStatus] = useState<LanServerStatus | null>(
    null,
  );
  const [copiedAddr, setCopiedAddr] = useState<string | null>(null);

  useEffect(() => setRemoteUrl(savedRemoteUrl), [savedRemoteUrl]);
  useEffect(() => setRemoteKey(savedRemoteKey), [savedRemoteKey]);
  useEffect(() => setRemoteModel(savedRemoteModel), [savedRemoteModel]);
  useEffect(() => setServerPort(String(savedServerPort)), [savedServerPort]);
  useEffect(() => setServerKey(savedServerKey), [savedServerKey]);

  const refreshServerStatus = useCallback(async () => {
    try {
      const status = await commands.getLanServerStatus();
      setServerStatus(status);
    } catch (err) {
      console.warn("Failed to fetch LAN server status:", err);
    }
  }, []);

  useEffect(() => {
    refreshServerStatus();
  }, [refreshServerStatus, serverEnabled, savedServerPort]);

  const handleTestConnection = async () => {
    const trimmedUrl = remoteUrl.trim();
    if (trimmedUrl !== savedRemoteUrl) {
      await updateSetting("remote_transcription_url", trimmedUrl);
    }
    if (remoteKey !== savedRemoteKey) {
      await updateSetting("remote_transcription_api_key", remoteKey);
    }
    setTesting(true);
    setTestStatus(null);
    try {
      const res = await commands.testRemoteTranscriptionConnection(
        trimmedUrl,
        remoteKey,
      );
      if (res.status === "ok") {
        setTestStatus(res.data);
      } else {
        setTestStatus({ ok: false, message: res.error, model: null });
      }
    } finally {
      setTesting(false);
    }
  };

  const handleServerPortBlur = async () => {
    const parsed = Number.parseInt(serverPort, 10);
    if (!Number.isFinite(parsed) || parsed < 1024 || parsed > 65535) {
      setServerPort(String(savedServerPort));
      return;
    }
    if (parsed !== savedServerPort) {
      await updateSetting("lan_server_port", parsed);
      await refreshServerStatus();
    }
  };

  const handleCopyAddress = async (addr: string) => {
    try {
      await navigator.clipboard.writeText(addr);
      setCopiedAddr(addr);
      setTimeout(() => setCopiedAddr(null), 1500);
    } catch (err) {
      console.warn("Failed to copy LAN address:", err);
    }
  };

  return (
    <SettingsGroup title={t("settings.lanTranscription.title")}>
      <ToggleSwitch
        checked={remoteEnabled}
        onChange={(checked) =>
          updateSetting("remote_transcription_enabled", checked)
        }
        isUpdating={isUpdating("remote_transcription_enabled")}
        label={t("settings.lanTranscription.remote.enabled.title")}
        description={t("settings.lanTranscription.remote.enabled.description")}
        descriptionMode="tooltip"
        grouped={true}
      />

      {remoteEnabled && (
        <>
          <SettingContainer
            title={t("settings.lanTranscription.remote.url.title")}
            description={t("settings.lanTranscription.remote.url.description")}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <div className="flex items-center gap-2">
              <Input
                type="text"
                value={remoteUrl}
                onChange={(e) => setRemoteUrl(e.target.value)}
                onBlur={() => {
                  const trimmed = remoteUrl.trim();
                  if (trimmed !== savedRemoteUrl) {
                    updateSetting("remote_transcription_url", trimmed);
                  }
                }}
                placeholder={t(
                  "settings.lanTranscription.remote.url.placeholder",
                )}
                className="min-w-[240px]"
                variant="compact"
              />
              <Button
                variant="secondary"
                size="sm"
                onClick={handleTestConnection}
                disabled={testing || !remoteUrl.trim()}
              >
                {testing
                  ? t("settings.lanTranscription.remote.testing")
                  : t("settings.lanTranscription.remote.test")}
              </Button>
            </div>
          </SettingContainer>

          {testStatus && (
            <div className="px-4 py-2">
              <Alert variant={testStatus.ok ? "info" : "error"} contained>
                {testStatus.ok
                  ? testStatus.model
                    ? t("settings.lanTranscription.remote.connectedWithModel", {
                        model: testStatus.model,
                      })
                    : t("settings.lanTranscription.remote.connected")
                  : testStatus.message}
              </Alert>
            </div>
          )}

          <SettingContainer
            title={t("settings.lanTranscription.remote.apiKey.title")}
            description={t(
              "settings.lanTranscription.remote.apiKey.description",
            )}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <Input
              type="password"
              value={remoteKey}
              onChange={(e) => setRemoteKey(e.target.value)}
              onBlur={() => {
                if (remoteKey !== savedRemoteKey) {
                  updateSetting("remote_transcription_api_key", remoteKey);
                }
              }}
              placeholder={t(
                "settings.lanTranscription.remote.apiKey.placeholder",
              )}
              className="min-w-[240px]"
              variant="compact"
            />
          </SettingContainer>

          <SettingContainer
            title={t("settings.lanTranscription.remote.model.title")}
            description={t(
              "settings.lanTranscription.remote.model.description",
            )}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <Input
              type="text"
              value={remoteModel}
              onChange={(e) => setRemoteModel(e.target.value)}
              onBlur={() => {
                const trimmed = remoteModel.trim();
                if (trimmed !== savedRemoteModel) {
                  updateSetting("remote_transcription_model", trimmed);
                }
              }}
              placeholder={t(
                "settings.lanTranscription.remote.model.placeholder",
              )}
              className="min-w-[240px]"
              variant="compact"
            />
          </SettingContainer>

          <ToggleSwitch
            checked={fallbackLocal}
            onChange={(checked) =>
              updateSetting("remote_transcription_fallback_local", checked)
            }
            isUpdating={isUpdating("remote_transcription_fallback_local")}
            label={t("settings.lanTranscription.remote.fallbackLocal.title")}
            description={t(
              "settings.lanTranscription.remote.fallbackLocal.description",
            )}
            descriptionMode="tooltip"
            grouped={true}
          />
        </>
      )}

      <ToggleSwitch
        checked={serverEnabled}
        onChange={async (checked) => {
          await updateSetting("lan_server_enabled", checked);
          await refreshServerStatus();
        }}
        isUpdating={isUpdating("lan_server_enabled")}
        label={t("settings.lanTranscription.server.enabled.title")}
        description={t("settings.lanTranscription.server.enabled.description")}
        descriptionMode="tooltip"
        grouped={true}
      />

      {serverEnabled && (
        <>
          <SettingContainer
            title={t("settings.lanTranscription.server.port.title")}
            description={t("settings.lanTranscription.server.port.description")}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <Input
              type="number"
              min={1024}
              max={65535}
              value={serverPort}
              onChange={(e) => setServerPort(e.target.value)}
              onBlur={handleServerPortBlur}
              className="w-28"
              variant="compact"
            />
          </SettingContainer>

          <SettingContainer
            title={t("settings.lanTranscription.server.apiKey.title")}
            description={t(
              "settings.lanTranscription.server.apiKey.description",
            )}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <Input
              type="password"
              value={serverKey}
              onChange={(e) => setServerKey(e.target.value)}
              onBlur={() => {
                if (serverKey !== savedServerKey) {
                  updateSetting("lan_server_api_key", serverKey);
                }
              }}
              placeholder={t(
                "settings.lanTranscription.server.apiKey.placeholder",
              )}
              className="min-w-[240px]"
              variant="compact"
            />
          </SettingContainer>

          <SettingContainer
            title={t("settings.lanTranscription.server.address.title")}
            description={t(
              "settings.lanTranscription.server.address.description",
            )}
            descriptionMode="tooltip"
            layout="stacked"
            grouped={true}
          >
            <div className="flex flex-col gap-2">
              {serverStatus?.error ? (
                <Alert variant="error" contained>
                  {serverStatus.error}
                </Alert>
              ) : (
                <div className="flex flex-wrap items-center gap-2">
                  {(serverStatus?.addresses ?? []).map((addr) => (
                    <div
                      key={addr}
                      className="flex items-center gap-1.5 px-2.5 py-1 rounded-md bg-wash border border-line text-xs font-mono"
                    >
                      <span>{addr}</span>
                      <button
                        type="button"
                        onClick={() => handleCopyAddress(addr)}
                        className="p-0.5 hover:text-logo-primary cursor-pointer"
                        aria-label={t("settings.lanTranscription.server.copy")}
                      >
                        {copiedAddr === addr ? (
                          <Check className="w-3.5 h-3.5" />
                        ) : (
                          <Copy className="w-3.5 h-3.5" />
                        )}
                      </button>
                    </div>
                  ))}
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={refreshServerStatus}
                    aria-label={t("settings.lanTranscription.server.refresh")}
                  >
                    <RefreshCw className="w-3.5 h-3.5" />
                  </Button>
                </div>
              )}
            </div>
          </SettingContainer>
        </>
      )}
    </SettingsGroup>
  );
};
