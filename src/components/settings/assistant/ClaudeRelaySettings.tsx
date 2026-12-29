import React, { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { listen } from "@tauri-apps/api/event";
import { commands, type ClaudeRelayStatus, type Result } from "@/bindings";
import { SettingContainer, SettingsGroup, ToggleSwitch } from "@/components/ui";
import { Input } from "@/components/ui/Input";
import { useSettings } from "@/hooks/useSettings";

export const ClaudeRelaySettings: React.FC = () => {
  const { t } = useTranslation();
  const { settings, refreshSettings } = useSettings();
  const [status, setStatus] = useState<ClaudeRelayStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [port, setPort] = useState("7860");
  const [seconds, setSeconds] = useState("30");
  const [projects, setProjects] = useState("");
  const [terminal, setTerminal] = useState("");

  const editing = useRef(new Set<string>());
  useEffect(() => {
    if (!editing.current.has("port"))
      setPort(String(settings?.claude_relay_port ?? 7860));
    if (!editing.current.has("seconds"))
      setSeconds(String(settings?.claude_relay_progress_seconds ?? 30));
    if (!editing.current.has("projects"))
      setProjects(settings?.claude_relay_projects_dir ?? "");
    if (!editing.current.has("terminal"))
      setTerminal(settings?.claude_relay_terminal ?? "");
  }, [
    settings?.claude_relay_port,
    settings?.claude_relay_progress_seconds,
    settings?.claude_relay_projects_dir,
    settings?.claude_relay_terminal,
  ]);

  useEffect(() => {
    let active = true;
    let eventSeen = false;
    let off: (() => void) | undefined;
    void (async () => {
      try {
        off = await listen<ClaudeRelayStatus>(
          "claude-relay-status",
          ({ payload }) => {
            eventSeen = true;
            if (active) setStatus(payload);
          },
        );
        if (!active) {
          off();
          return;
        }
        const initial = await commands.claudeRelayStatus();
        if (active && !eventSeen) setStatus(initial);
      } catch (cause) {
        if (active) setError(String(cause));
      }
    })();
    return () => {
      active = false;
      off?.();
    };
  }, []);

  const save = async (request: Promise<Result<null, string>>) => {
    try {
      const result = await request;
      if (result.status === "error") throw result.error;
      setError(null);
      await refreshSettings();
    } catch (cause) {
      setError(String(cause));
    }
  };
  const number = (
    value: string,
    min: number,
    max: number,
    current: number,
    setter: (value: number) => Promise<Result<null, string>>,
  ) => {
    const parsed = Number(value);
    if (
      !value.trim() ||
      !Number.isInteger(parsed) ||
      parsed < min ||
      parsed > max
    ) {
      setError(t("settings.claudeRelay.range", { min, max }));
      return;
    }
    if (parsed !== current) void save(setter(parsed));
  };
  const key = "settings.claudeRelay";
  return (
    <SettingsGroup title={t(`${key}.title`)}>
      <ToggleSwitch
        grouped
        checked={settings?.claude_relay_enabled ?? false}
        onChange={(value) => void save(commands.setClaudeRelayEnabled(value))}
        label={t(`${key}.enabled`)}
      />
      <SettingContainer
        grouped
        title={t(`${key}.status`)}
        description={
          status?.state === "PortInUse" || status?.state === "Error"
            ? t(`${key}.retry`)
            : undefined
        }
        layout="stacked"
      >
        <p className="text-sm text-muted">
          {status ? t(`${key}.states.${status.state}`) : t(`${key}.loading`)}
          {status?.detail ? `: ${status.detail}` : ""}
        </p>
        {error && (
          <p role="alert" className="text-sm text-error">
            {error}
          </p>
        )}
      </SettingContainer>
      <SettingContainer grouped title={t(`${key}.sessions`)} layout="stacked">
        {status?.sessions.length ? (
          <ul>
            {status.sessions.map((session, index) => (
              <li
                key={`${session.name}-${index}`}
                className="text-sm text-muted"
              >
                {session.name} —{" "}
                {t(
                  `${key}.activity.${session.waiting ? "waiting" : session.running ? "running" : "idle"}`,
                )}
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-sm text-muted">{t(`${key}.empty`)}</p>
        )}
      </SettingContainer>
      <SettingContainer grouped title={t(`${key}.port`)}>
        <Input
          aria-label={t(`${key}.port`)}
          type="number"
          min={1024}
          max={65535}
          value={port}
          onChange={(e) => setPort(e.target.value)}
          onFocus={() => editing.current.add("port")}
          onBlur={() => {
            editing.current.delete("port");
            number(
              port,
              1024,
              65535,
              settings?.claude_relay_port ?? 7860,
              commands.setClaudeRelayPort,
            );
          }}
        />
      </SettingContainer>
      <SettingContainer grouped title={t(`${key}.projects`)}>
        <Input
          aria-label={t(`${key}.projects`)}
          value={projects}
          onChange={(e) => setProjects(e.target.value)}
          onFocus={() => editing.current.add("projects")}
          onBlur={() => {
            editing.current.delete("projects");
            const value = projects.trim() || null;
            if (value !== (settings?.claude_relay_projects_dir ?? null))
              void save(commands.setClaudeRelayProjectsDir(value));
          }}
        />
      </SettingContainer>
      <SettingContainer grouped title={t(`${key}.terminal`)}>
        <Input
          aria-label={t(`${key}.terminal`)}
          value={terminal}
          onChange={(e) => setTerminal(e.target.value)}
          onFocus={() => editing.current.add("terminal")}
          onBlur={() => {
            editing.current.delete("terminal");
            const value = terminal.trim() || null;
            if (value !== (settings?.claude_relay_terminal ?? null))
              void save(commands.setClaudeRelayTerminal(value));
          }}
        />
      </SettingContainer>
      <SettingContainer grouped title={t(`${key}.interval`)}>
        <Input
          aria-label={t(`${key}.interval`)}
          type="number"
          min={10}
          max={300}
          value={seconds}
          onChange={(e) => setSeconds(e.target.value)}
          onFocus={() => editing.current.add("seconds")}
          onBlur={() => {
            editing.current.delete("seconds");
            number(
              seconds,
              10,
              300,
              settings?.claude_relay_progress_seconds ?? 30,
              commands.setClaudeRelayProgressSeconds,
            );
          }}
        />
      </SettingContainer>
    </SettingsGroup>
  );
};
