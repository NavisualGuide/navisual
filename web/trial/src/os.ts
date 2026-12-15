// The computer's system, as the browser tells it: sent to the AI as the app's [System] line
// (prompts.rs os_context), and used to say the app is Windows-only on a Mac.
//
// Chromium answers with the real version through User-Agent Client Hints (Windows 11 is
// platformVersion 13 or higher). Other browsers freeze the user-agent string ("Windows NT 10.0"
// on 10 and 11 alike, macOS stuck at 10.15.7), so only the system's name is taken from it: a
// wrong version is worse than none (the app's own rule, lib.rs os_context_line).

type Hints = { platform?: string; platformVersion?: string };
interface UAData {
  platform: string;
  getHighEntropyValues(h: string[]): Promise<Hints>;
}

/** "Windows", "macOS", "Linux", "ChromeOS", or "" when it cannot be told. */
export function osName(): string {
  const uad = (navigator as Navigator & { userAgentData?: UAData }).userAgentData;
  const p = (uad?.platform || navigator.userAgent).toLowerCase();
  if (p.includes('win')) return 'Windows';
  if (p.includes('mac')) return 'macOS';
  if (p.includes('cros') || p.includes('chrome os')) return 'ChromeOS';
  if (p.includes('linux')) return 'Linux';
  return '';
}

export const onWindows = () => osName() === 'Windows';

/** "Windows 11", "Windows 10", "macOS 15.1", or the bare name when the version is not told. */
export async function osLine(): Promise<string> {
  const name = osName();
  const uad = (navigator as Navigator & { userAgentData?: UAData }).userAgentData;
  if (!name || !uad) return name;
  try {
    const v = (await uad.getHighEntropyValues(['platformVersion'])).platformVersion ?? '';
    const [major, minor] = v.split('.').map((n) => parseInt(n, 10));
    if (!Number.isFinite(major)) return name;
    if (name === 'Windows') return major >= 13 ? 'Windows 11' : major >= 1 ? 'Windows 10' : name;
    if (name === 'macOS') return Number.isFinite(minor) ? `macOS ${major}.${minor}` : `macOS ${major}`;
    return name;
  } catch {
    return name;
  }
}
