// The web trial's words, in English and Simplified Chinese. Its own small dictionary rather than
// the app's src/locales: none of these sentences appear in the app, and the app's check:i18n
// gate would count them as unreferenced keys. `zh` must have every key `en` has (a type error
// otherwise), so a missing translation cannot ship.
//
// Every sentence that describes the app or the trial must stay true against the code
// (CLAUDE.md rule 8; web-trial-plan.md 3.1): no model names, no percentages.

import { SITE } from './config';
import { osName } from './os';

const en = {
  pageTitle: 'Navisual web trial',
  title: 'Web trial',
  lead: 'It follows what is on your screen and tells you what to click, one step at a time.',
  compareIntro: 'Compared with the app:',
  colTrial: 'Web trial',
  colApp: 'The app (Windows, free download)',
  rowWhere: 'Where',
  rowWhereTrial: 'A zoomed picture in the Navisual window; the dashed box is an estimate',
  rowWhereApp: 'The pointer sits on the button on your screen, checked on your PC first',
  rowFollow: 'Following',
  rowFollowTrial: 'Look back and forth between the Navisual window and your app; move on after each step',
  rowFollowApp: 'No looking back and forth; a hotkey moves on, or turn on Autopilot and it follows the screen',
  rowSees: 'What it sees',
  rowSeesTrial: 'The screen, window or tab you share (a window leaves out the menus it opens)',
  rowSeesApp: 'Only the window (or screen) you pick',
  rowSteps: 'Steps',
  rowStepsTrial: '{n}',
  rowStepsApp: '30 free, then pay as you go',
  start: 'Start Navisual Web',
  startHow:
    'After you press Start Navisual Web, choose what to share, then type what you want to do in the Navisual window. Choose "Entire screen" if you can: with a single window or tab, the menus that open from it and other apps are not in the picture.',
  checking: 'Checking that you are not a robot…',
  privacy:
    'Your screen goes only to the AI and is not kept on our servers. We log the task you type (up to 500 characters) to improve Navisual.',
  privacyLink: 'Privacy',
  closeFirst: 'Before you share, close anything you would not want an AI to see.',
  unsupported:
    'This browser cannot run the web trial: it needs a floating window and screen sharing. Open this page in Chrome, Edge or Firefox on a computer.',
  shareUnsupported:
    'This browser cannot share the screen with a page (a browser built into another app often cannot). Open this page in Chrome, Edge or Firefox.',
  macNote: 'The Mac app is coming soon; for now the app is Windows-only.',
  download: 'Download the app (Windows)',
  downloadMac: 'The Mac app is coming soon. About Navisual',
  downloadOther: 'The app is for Windows for now. About Navisual',
  running: 'The trial is running in the floating Navisual window.',
  reopen: 'Open the Navisual window again',
  endedTitle: 'That was the trial',
  ended: 'The app points right at the button on your screen, and it is free to download.',
  // The floating window
  taskPlaceholder: 'What do you want to do? For example: turn on dark mode',
  go: 'Show me',
  stepsLeft: '{n} steps left',
  idle: 'Type what you want to do, then press "Show me".',
  thinking: 'Thinking…',
  estimate: 'The dashed box is an estimate. The app puts the pointer right on the button.',
  noBox: 'No position for this step. Follow the words.',
  next: '→ Next',
  wrong: '✗ Wrong',
  speak: 'Read it aloud',
  dwellHint: 'Rest the mouse on Next for a second to move on, with no click: a click closes menus like Start.',
  stepOf: 'Step {i} of {n}',
  // While a task is under way the box continues it, as the app's does (App.svelte `guide`).
  followUp: '\u21a9 Follow up',
  sendAnswer: '\u21a9 Send answer',
  newTask: '\uff0b New task',
  followUpPlaceholder: 'Ask about this step, or say what happened',
  answerPlaceholder: 'Your answer',
  pasteLabel: 'To paste:',
  copy: 'Copy',
  shareStopped: 'Screen sharing stopped.',
  stopSharing: 'Stop sharing',
  seeShot: 'See the whole picture sent',
  hideShot: 'Back to the zoomed picture',
  shotNote: 'Exactly what the AI received for this step. A grey block is the Navisual window, blanked so the AI does not read it: anything behind it is hidden from the AI too, so move the window aside.',
  shareAgain: 'Choose what to share',
  shareFailed: 'Nothing is shared yet. Press the button and choose "Entire screen" if you can.',
  notWholeScreen: 'Only one window is shared: its pop-up menus and other apps are out of view, so a step about them may be wrong. The app has no such limit.',
  shareWhole: 'Share the entire screen instead',
  handedTask: 'Your task: {task}',
  pickerTitle: 'In the browser’s share box:',
  pickerTab: 'Tab',
  pickerWindow: 'Window',
  pickerScreen: 'Entire screen',
  pickerBest: 'recommended',
  copyLink: 'Copy the link',
  copied: 'Copied',
  onPhone: 'The web trial needs a computer: open this page in Chrome, Edge or Firefox on a computer. Meanwhile, here is what it looks like:',
  watchDemo: 'Here is what it looks like:',
  noSteps: 'The AI gave no step. Try saying it another way.',
  errExhausted: 'The {n} trial steps are used up.',
  errBusy: 'This network has used today\'s trial steps. Try again tomorrow, or download the app.',
  errUnavailable: 'The AI did not answer. Please try again.',
  errOff: 'The web trial is closed for now.',
  errVerify: 'The robot check did not pass. Reload the page and try again.',
  errOther: 'Something went wrong: {msg}',
  // Registering (web-trial-plan.md 8.5). Only the account is made here: the coins need the app,
  // which is the only thing that can say which computer claims them.
  regTitle: 'Get {coins} free coins for the app',
  regLead: 'Register with your email now. Then download the app and sign in with the same email: the coins arrive on your first sign-in. Offer ends {date}.',
  regEmail: 'Your email',
  regSend: 'Send code',
  regSent: 'We sent a code to {email}. Enter it here:',
  regCode: 'Code from the email',
  regConfirm: 'Register',
  regResend: 'Resend code',
  regOther: 'Use a different email',
  regHelp: 'No email? It can take a minute or two. Look in your spam or junk folder, then press Resend code.',
  regResent: 'A new code is on its way.',
  regDone: 'Registered as {email}. Download the app and sign in there with this email: the {coins} coins arrive on your first sign-in.',
  regTaken: 'This email already has a Navisual account. Download the app and sign in with it there.',
  regTooSoon: 'Wait a minute before asking for another code.',
  regWrong: 'That code is wrong or has expired. Check it, or press Resend code.',
  regBadEmail: 'That does not look like an email address.',
  regFailed: 'That did not work: {msg}',
  regAgree: 'By registering you agree to our',
  regTerms: 'Terms',
  regAnd: 'and',
  regPrivacy: 'Privacy Policy',
  regEnd: '.',
  regHide: 'Hide',
} as const;

export type Key = keyof typeof en;

const zh: Record<Key, string> = {
  pageTitle: 'Navisual 网页试用版',
  title: '网页试用版',
  lead: '跟着你的屏幕内容，一步一步告诉你点哪里。',
  compareIntro: '和正式版相比：',
  colTrial: '网页试用版',
  colApp: '正式版（Windows，免费下载）',
  rowWhere: '指在哪',
  rowWhereTrial: '网页版 Navisual 里一张放大图，虚线框是估计的位置',
  rowWhereApp: '指针直接画在你屏幕的按钮上，本机核实过才指',
  rowFollow: '怎么跟',
  rowFollowTrial: '在网页版 Navisual 和应用之间来回看；每一步做完再继续',
  rowFollowApp: '不用来回看；快捷键继续，也能开 Autopilot，屏幕一变自动跟上',
  rowSees: '看到什么',
  rowSeesTrial: '你共享的屏幕、窗口或标签页（只共享窗口时，它弹出的菜单看不到）',
  rowSeesApp: '只看你选的窗口（或你选的屏幕）',
  rowSteps: '能用几步',
  rowStepsTrial: '{n} 步',
  rowStepsApp: '免费 30 次，之后按次付费',
  start: '启动网页版 Navisual',
  startHow: '点「启动网页版 Navisual」后，选要共享的画面，再在网页版 Navisual 里写下你想做的事。最好选「整个屏幕」：只共享一个窗口或标签页的话，从它弹出的菜单和别的应用都不在画面里。',
  checking: '正在确认你不是机器人……',
  privacy: '屏幕画面只发给 AI，不存在我们的服务器上。我们会记录你输入的任务（最多 500 字），用来改进 Navisual。',
  privacyLink: '隐私说明',
  closeFirst: '共享之前，先关掉不想让 AI 看到的东西。',
  unsupported: '这个浏览器用不了网页试用版：它需要浮动窗口和屏幕共享。请在电脑上用 Chrome、Edge 或 Firefox 打开本页。',
  shareUnsupported: '这个浏览器不能把屏幕共享给网页（其他软件里内嵌的浏览器常常不行）。请用 Chrome、Edge 或 Firefox 打开本页。',
  macNote: 'Mac 版即将推出，正式版目前只有 Windows 版。',
  download: '下载正式版（Windows）',
  downloadMac: 'Mac 版即将推出 · 了解 Navisual',
  downloadOther: '正式版目前只有 Windows 版 · 了解 Navisual',
  running: '网页版 Navisual 已经在浮动窗口里打开了。',
  reopen: '重新打开网页版 Navisual',
  endedTitle: '试用结束了',
  ended: '正式版会把指针直接指在你屏幕的按钮上，免费下载。',
  taskPlaceholder: '你想做什么？例如：怎么打开深色模式',
  go: '带我做',
  stepsLeft: '还剩 {n} 步',
  idle: '写下你想做的事，点「带我做」。',
  thinking: '思考中…',
  estimate: '虚线框是估计的位置。正式版会把指针直接指在按钮上。',
  noBox: '这一步没有估计位置，照文字做。',
  next: '→ 下一步',
  wrong: '✗ 不对',
  speak: '朗读',
  dwellHint: '鼠标在「下一步」上停一秒就继续，不用点：点了会关掉开始菜单这类弹出的菜单。',
  stepOf: '第 {i}/{n} 小步',
  followUp: '\u21a9 追问',
  sendAnswer: '\u21a9 发送回答',
  newTask: '\uff0b 新任务',
  followUpPlaceholder: '问这一步，或说说出了什么情况',
  answerPlaceholder: '你的回答',
  pasteLabel: '要粘贴的内容：',
  copy: '复制',
  shareStopped: '屏幕共享停止了。',
  stopSharing: '停止共享',
  seeShot: '看发给 AI 的整张画面',
  hideShot: '回到放大图',
  shotNote: '这就是这一步 AI 收到的画面。灰色方块是网页版 Navisual 的窗口，发送前涂掉了，免得 AI 把它当成要操作的内容；它挡住的东西 AI 也看不到，请把窗口挪开。',
  shareAgain: '选择要共享的画面',
  shareFailed: '还没有共享画面。点下面的按钮，最好选「整个屏幕」。',
  notWholeScreen: '只共享了一个窗口：它弹出的菜单和别的应用看不到，相关步骤可能出错。下载的正式版没有这个限制。',
  shareWhole: '改为共享整个屏幕',
  handedTask: '你要做的事：{task}',
  pickerTitle: '在浏览器的共享框里：',
  pickerTab: '标签页',
  pickerWindow: '窗口',
  pickerScreen: '整个屏幕',
  pickerBest: '推荐',
  copyLink: '复制链接',
  copied: '已复制',
  onPhone: '网页试用版要在电脑上用：请在电脑上用 Chrome、Edge 或 Firefox 打开本页。先看看它是什么样子：',
  watchDemo: '先看看它是什么样子：',
  noSteps: 'AI 没有给出步骤，换个说法试试。',
  errExhausted: '试用的 {n} 步用完了。',
  errBusy: '这个网络今天的试用次数用完了，明天再来，或者下载正式版。',
  errUnavailable: 'AI 没有回应，请再试一次。',
  errOff: '网页试用暂时关闭了。',
  errVerify: '人机验证没有通过，请刷新页面再试。',
  errOther: '出错了：{msg}',
  regTitle: '注册，领 {coins} 金币（正式版用）',
  regLead: '现在用邮箱注册。下载正式版后用同一个邮箱登录，第一次登录时金币到账。活动截至 {date}。',
  regEmail: '你的邮箱',
  regSend: '发送验证码',
  regSent: '验证码已发到 {email}，请在这里输入：',
  regCode: '邮件里的验证码',
  regConfirm: '注册',
  regResend: '重新发送验证码',
  regOther: '换一个邮箱',
  regHelp: '没收到邮件？可能要等一两分钟。也看看垃圾邮件文件夹，再点“重新发送验证码”。',
  regResent: '新的验证码已发出。',
  regDone: '已注册：{email}。下载正式版，用这个邮箱登录，第一次登录时 {coins} 金币到账。',
  regTaken: '这个邮箱已经有 Navisual 账户了。下载正式版，用它登录就行。',
  regTooSoon: '请等一分钟再要新的验证码。',
  regWrong: '验证码不对或已过期。核对一下，或点“重新发送验证码”。',
  regBadEmail: '这看起来不是邮箱地址。',
  regFailed: '没有成功：{msg}',
  regAgree: '注册即表示你同意',
  regTerms: '服务条款',
  regAnd: '和',
  regPrivacy: '隐私政策',
  regEnd: '。',
  regHide: '收起',
};

export type Lang = 'en' | 'zh';

/** The page's language: `?lang=` first, then a /zh/ path, then the browser's own. */
export function pickLang(): Lang {
  const q = new URLSearchParams(location.search).get('lang');
  if (q === 'zh' || q === 'en') return q;
  if (/^\/zh(\/|$)/.test(location.pathname)) return 'zh';
  return navigator.language.toLowerCase().startsWith('zh') ? 'zh' : 'en';
}

export const lang: Lang = pickLang();
const dict: Record<Key, string> = lang === 'zh' ? zh : en;

export function t(key: Key, vars: Record<string, string | number> = {}): string {
  return dict[key].replace(/\{(\w+)\}/g, (m, k) => (k in vars ? String(vars[k]) : m));
}

export const siteUrl = (path: string) => `${SITE}${lang === 'zh' ? '/zh' : ''}${path}`;

/** The download link's words: on a Mac or anything else not Windows, that the app is not there yet
 * (founder, 2026-12-14: a Mac user finished the trial and clicked a Windows download). */
export const downloadLabel = (): string => {
  const os = osName();
  return t(os === 'Windows' || os === '' ? 'download' : os === 'macOS' ? 'downloadMac' : 'downloadOther');
};
