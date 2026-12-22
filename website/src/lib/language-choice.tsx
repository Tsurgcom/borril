import { type RouterState, useRouterState } from "@tanstack/react-router";
import {
  createContext,
  type ReactNode,
  use,
  useEffect,
  useSyncExternalStore,
} from "react";
import {
  defaultLanguage,
  type Language,
  languageCookie,
  languageCookieAge,
  languageParam,
  parseLanguage,
  referenceLanguage,
} from "./language";

const listeners = new Set<() => void>();
let chosen: Language | undefined;
let channel: BroadcastChannel | undefined;

function change(language: Language) {
  chosen = language;
  for (const listener of listeners) listener();
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  if (!channel) {
    channel = new BroadcastChannel(languageCookie);
    channel.onmessage = ({ data }) => {
      const language = parseLanguage(data);
      if (language) change(language);
    };
  }
  return () => {
    listeners.delete(listener);
  };
}

export function setLanguage(language: Language) {
  // biome-ignore lint/suspicious/noDocumentCookie: the Cookie Store API is missing outside secure contexts
  document.cookie = `${languageCookie}=${language}; Path=/; Max-Age=${languageCookieAge}; SameSite=Lax`;
  channel?.postMessage(language);
  change(language);
}

function shownLocation({ isLoading, resolvedLocation, location }: RouterState) {
  return (isLoading && resolvedLocation) || location;
}

const LanguageContext = createContext<Language>(defaultLanguage);

export function LanguageProvider({
  initial,
  children,
}: {
  initial: Language;
  children: ReactNode;
}) {
  const reference = useRouterState({
    select: (state) => referenceLanguage(shownLocation(state).pathname),
  });
  const linked = useRouterState({
    select: (state) => {
      const search: Record<string, unknown> = shownLocation(state).search;
      return parseLanguage(search[languageParam]);
    },
  });
  const stored = useSyncExternalStore(
    subscribe,
    () => chosen ?? initial,
    () => initial,
  );
  useEffect(() => {
    if (linked) setLanguage(linked);
  }, [linked]);
  return (
    <LanguageContext value={reference ?? linked ?? stored}>
      {children}
    </LanguageContext>
  );
}

export function useLanguage() {
  return use(LanguageContext);
}
