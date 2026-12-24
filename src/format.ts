import { translations, Language } from "./i18n";

export const formatBytes = (bytes: number): string => {
  if (bytes === 0) return "0 B";
  const k = 1024;
  const sizes = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return `${(bytes / Math.pow(k, i)).toFixed(1)} ${sizes[i]}`;
};

export const formatEta = (seconds: number, lang: Language = "tr"): string => {
  const dict = translations[lang] || translations.en;
  if (seconds <= 0 || !isFinite(seconds)) return `0 ${dict.secShort}`;
  if (seconds < 60) return `${Math.round(seconds)} ${dict.secShort}`;
  const m = Math.floor(seconds / 60);
  const s = Math.round(seconds % 60);
  if (m < 60) return `${m} ${dict.minShort} ${s} ${dict.secShort}`;
  const h = Math.floor(m / 60);
  const remM = m % 60;
  return `${h} ${dict.hourShort} ${remM} ${dict.minShort}`;
};
