import type { ToolStep, WorkState } from "./api/client";

export const STATE_WORD: Record<WorkState, string> = { planned: "예정", in_progress: "진행 중", waiting: "대기", stopped: "중단됨", done: "완료" };

export const SECRET_WRITE: Readonly<Record<string, string>> = { add: "비밀 정보 추가", change: "비밀 정보 변경", archive: "비밀 정보 보관" };

export const REASON_WORD: Readonly<Record<string, string>> = {
  decision: "결정 필요", feedback: "피드백", review: "검증 중", hold: "보류", blocked_by_item: "진행 대기",
  no_response: "응답 없음", unresponsive: "응답 없음", failed: "실패", rejected: "실패", result_missing: "결과 누락",
};

export const READING_WORD = { queued: "대기열", no_node: "머신 없음", verifying: "검증 중", ceiling: "결정 대기" } as const;
const wordIn = (map: Readonly<Record<string, string>>, key: string | null | undefined): string | null =>
  key && Object.hasOwn(map, key) ? map[key] : null;
export const reasonWord = (reason: string | null | undefined) => wordIn(REASON_WORD, reason);
export const todoWord = (reason: string | null | undefined) =>
  wordIn(STOP_WAIT, reason) ?? (reason === "blocked_by_item" ? STOP_WORD.why.blocked_by_item : null);

export function stateLabel(state: WorkState, reason?: string | null): string {
  if (reason === "queued" || reason === "no_node" || reason === "verifying" || reason === "ceiling") return READING_WORD[reason];
  const wait = todoWord(reason);
  if (wait) return state === "waiting" ? wait : `${STATE_WORD[state]} · ${wait}`;
  const word = reasonWord(reason);
  return word ? `${STATE_WORD[state]} · ${word}` : STATE_WORD[state];
}

export const SEP = " · ";
const JUST_NOW = "방금";
export const CRUMB = " › ";

export const W = {
  appToken: "앱 토큰", appTokenUnkept: "이 브라우저에는 보관할 수 없습니다", appTokenRefused: "이 토큰은 거절되었습니다",
  lensNoToken: "앱 토큰 없음", lensTokenRefused: "앱 토큰 거절됨", lensNoAgent: "에이전트 없음", enter: "들어가기",
  thisDevice: "이 기기", versionGroup: "버전", appVersion: "앱", coreVersion: "코어", forgetDevice: "이 기기에서 잊기",
  due: "마감일", done: "완료", notDone: "완료 안 됨", agents: "에이전트", goals: "목표", sidebar: "메뉴", wordmark: "LINA",
  activity: "활동", search: "검색", searchNone: "결과 없음", panel: "패널", resize: "폭 조절", back: "뒤로", ask: "질문",
  dueOverdue: "지남", dueToday: "오늘", dueWeek: "이번 주", agentGoals: "목표", why: "왜", follows: "이어서", decided: "결정",
  byDefault: "기본값", ownerWords: "내 말", todos: "할 일", cards: "작업", runs: "실행", todo: "할 일",
  stoppedCount: (n: number) => `중단됨 ${n}`,
  fresh: (seconds: number) => `갱신 ${seconds < 5 ? JUST_NOW : `${seconds}초 전`}`,
  connecting: "연결 중", stale: "갱신 지연", offline: "연결 끊김",
  readFailed: (source?: string) => (source ? `읽기 실패: ${source}` : "읽기 실패"),
  loading: "불러오는 중", notFound: "찾을 수 없음", empty: "없음", send: "보내기", sendWhyBusy: "보내는 중",
  justNow: JUST_NOW, writeFailed: "보내지 못함", answerField: "답 달기", answered: "답함", undo: "되돌리기", cancel: "취소", retry: "다시 시도",
  untitled: "제목 없음", newest: (time: string) => `가장 최근 ${time}`, needsCheck: "확인 필요", waitReview: "검증 중",
  errOpenTodos: "열린 할 일 있음", errUndoExpired: "10분 지나 되돌릴 수 없음", errNotOwnersMark: "되돌릴 완료 표시 없음",
  errNotReopenable: "직접 완료한 할 일만 다시 열 수 있음", errNoDecision: "열린 결정 없음", errClosed: "이미 닫힌 항목",
  errNoText: "글 없음", errTextLength: "글은 2000자까지", errTooMany: "쓰기가 너무 많음", errSignInRunning: "로그인 진행 중",
  approvalReject: "거절", approvalApprove: "승인", approvalAsked: "승인",
  restorable: "복원 가능",
  talk: "대화", talkField: "메시지", talkStop: "중단", afterThis: "이 다음에", replying: "답하는 중",
  toLatest: (unseen: number) => (unseen ? `맨 아래로 ${unseen}` : "맨 아래로"),
  talkDate: (month: number, date: number, year: number | null) => (year ? `${year}년 ${month}월 ${date}일` : `${month}월 ${date}일`),
  talkBusy: "에이전트가 바쁨", talkDown: "에이전트 연결 안 됨", talkNoAgent: "맡은 에이전트 없음",
  assignedBot: (name: string) => `맡은 에이전트${SEP}${name}`, forwardedFrom: (from: string) => `전달됨${SEP}${from}`, talkTooLong: "글은 4000자까지", talkFailed: "답을 받지 못함", talkUnsent: "보내지 못함", talkUnsentTurn: "보내지 못한 메시지", talkResend: "다시 보내기",
  talkPicturesTooLarge: "사진은 20MB까지", talkAttachPicture: "사진 붙이기", talkAttached: "붙인 것", talkReferenceList: "파일과 주소",
  talkPictureNo: (n: number) => `사진 ${n}`, talkRemovePicture: (n: number) => `사진 ${n} 빼기`, talkRemoveReference: (target: string) => `${target} 빼기`, talkViewReference: "도구",
  talkSentPicture: (n: number) => `보낸 사진 ${n}`, talkPictureFailed: "사진을 불러오지 못함",
  talkFailedCause: {
    refused: "모델이 요청을 거절함", unreachable: "모델에 연결 안 됨", limit: "사용 한도 도달",
    ended_early: "답이 중간에 끊김", repeated: "같은 호출이 되풀이됨", store: "대화를 저장하지 못함",
  } as Readonly<Record<string, string>>,
  talkLimitUntil: (at: string) => `사용 한도 도달${SEP}${at}에 풀림`,
  talkUnknownAgent: "없는 에이전트", historyFailed: "지난 대화를 읽지 못함",
  tabWork: "작업", me: "나", desk: "데스크", deskInbox: "인박스", deskAreas: "영역", today: "오늘", bell: "알림", close: "닫기",
  todoLater: "나중", kept: (name: string) => `${name} 챙김`,
  talkTo: (name: string) => {
    const last = name.charCodeAt(name.length - 1) - 0xac00;
    return `${name}${last >= 0 && last < 11172 && last % 28 ? "과" : "와"} 대화 ›`;
  },
  panelWide: "크게 보기", atLeast: (n: number) => `${n}+`, readMore: "더 보기", quickAdd: "할 일 추가", quickAddField: "할 일",
  save: "저장", errTextMax: (n: number) => `글은 ${n}자까지`, saveFailed: "저장하지 못함 · 다시 시도",
  errGuide: (rules: string, subject: string) => `글쓰기 규칙 · ${rules} 없는 ${subject}만 저장됨`,
  errGuideAny: (subject: string) => `글쓰기 규칙에 맞지 않는 ${subject} · 번호, 명령·옵션, 경로, 내부 이름, 괄호, 앞의 '이름: ' 꼬리표는 뺌`,
  guideTitle: "제목", guideText: "글",
  guideRule: { number: "번호", command: "명령·옵션", path: "경로", internalName: "내부 이름", parentheses: "괄호", tag: "앞의 '이름: ' 꼬리표", device: "기기 이름" },
  talkMissing: "찾을 수 없는 대화",
  markDone: (title: string) => `${title} 완료로 표시`, reopen: (title: string) => `${title} 다시 열기`,
  renameGoal: (title: string) => `${title} 이름 바꾸기`, goalTitle: "목표 이름",
  renameRefused: { empty_title: "목표 이름이 비어 있음", unknown_item: "찾을 수 없는 목표", not_owner_device: "이 기기에서는 바꿀 수 없음" } as Readonly<Record<string, string>>,
  renameFailed: "이름을 바꾸지 못함 · 다시 시도", record: "기록", yesterday: "어제",
  pushRow: "알림 받기", pushAddToHome: "공유 › 홈 화면에 추가 후 켤 수 있음", pushUnsupported: "이 브라우저는 받을 수 없음",
  pushBlocked: "브라우저에서 알림 차단됨", pushUnknown: "알림 설정을 읽지 못함", pushOnFailed: "켜지 못함", pushOffFailed: "끄지 못함",
  settings: "설정", settingsReadOnly: "이 기기에서는 볼 수만 있습니다", settingsStale: "다른 곳에서 먼저 바뀌었습니다 · 새로 읽었습니다",
  more: (n: number) => `외 ${n}개`, defaults: "기본값", defaultValue: "기본값", ownModel: "자체 모델",
  defaultRunner: "기본 모델", fallbackModel: "대체 모델", followDefault: "기본값 따름",
  toolState: { passing: "정상", failing: "실패" } as Readonly<Record<string, string>>,
  failureWord: { no_start: "시작 안 됨", version: "버전 안 맞음", timeout: "시간 초과", no_token: "로그인 필요", sandbox: "샌드박스 오류", unknown: "알 수 없는 오류" } as Readonly<Record<string, string>>,
  toolFailing: (name: string) => `${name} 실패`, signIn: "로그인", workModels: "작업 모델",
  turnOn: "켜기", switchOn: "켜짐", switchOff: "꺼짐", turnedOn: "켬", turnedOff: "끔",
  model: "모델", effort: "생각 깊이",
  effortWord: { none: "없음", minimal: "최소", low: "낮음", medium: "보통", high: "높음", xhigh: "매우 높음" } as Readonly<Record<string, string>>,
  access: "접근 권한", accessWord: { "read-only": "읽기만", "workspace-write": "작업 폴더 쓰기", full: "전체" } as Readonly<Record<string, string>>,
  command: "명령", rules: "배정 규칙", ruleOther: "그 외", ruleTo: (label: string, runner: string) => `${label} → ${runner}`,
  edit: "편집", editDone: "완료", ruleAdd: "규칙 추가", ruleLabel: "라벨", ruleSize: "크기", add: "추가",
  remove: (what: string) => `${what} 삭제`, moveUp: (what: string) => `${what} 위로`, moveDown: (what: string) => `${what} 아래로`,
  machine: "머신", workMachines: "작업 머신", fileMachines: "파일 머신", myDevices: "내 기기",
  nodes: "노드", nodeJoin: "노드 추가", nodeName: "노드 이름", nodeInvite: "코드 받기", nodeWaiting: "참여 대기", nodeJoined: "참여함",
  nodeValid: (time: string) => `${time} 동안 유효`, toolFailed: (tool: string, why: string) => `${tool} ${why}`,
  osWord: { linux: "리눅스", macos: "macOS" } as Readonly<Record<string, string>>, cpuCount: (n: number) => `프로세서 ${n}개`, memoryGb: (n: number) => `메모리 ${n} GB`, gpuCount: (n: number) => `GPU ${n}개`,
  errNodeName: "이름이 올바르지 않음", errNodeExists: "이미 참여한 이름", errNoKeeper: "맡을 에이전트 없음",
  connected: "연결됨", statusOnly: "상태만 봅니다", concurrency: "동시 작업",
  fewer: (what: string) => `${what} 줄이기`, moreOf: (what: string) => `${what} 늘리기`,
  repoWork: "저장소 작업", fastMachine: "빠른 머신", models: "모델", modelsOn: (n: number) => `켜진 모델 ${n}개`,
  quotaLeft: (left: number, reset: string | null) => [`남은 양 ${Math.round(left)}%`, reset].filter(Boolean).join(SEP),
  usedUp: "다 씀", quotaUnknown: "확인 못 함",
  modelsDown: (time: string) => `모델 상태 읽기 실패 · ${time} 기준`, asOf: (time: string) => `${time} 기준`, noAccount: "계정 없음",
  history: "기록", allHistory: "모든 기록",
  byKind: { app: "앱", cli: "CLI", outside: "바깥 편집", rollback: "되돌리기" } as Readonly<Record<string, string>>,
  noChange: "바뀐 것 없음", added: (what: string) => `${what} 추가`, rule: (name: string) => `${name} 규칙`,
  ruleOrder: "배정 규칙 순서", alias: (name: string) => `${name} 별칭`, modeDefault: (mode: string) => `${mode} 기본`,
  rollbackOne: "한 단계 되돌리기", rollbackQuestion: "이전 설정으로 되돌립니다. 되돌리기도 기록에 남습니다.", rollbackConfirm: "이전 설정으로 되돌리기",
  stuck: "문제 생김", restAsRecommended: "나머지는 추천대로", answer: "답",
};

export const GOAL_ASK = {
  state: { stuck: "문제 생김", stopped: "한도 도달" } as Readonly<Record<string, string>>,
  choice: { continue: "계속하기", change: "방향 바꾸기", stop: "그만두기" } as Readonly<Record<string, string>>,
};
export const DECISION_CHOICE: Readonly<Record<string, string>> = { keep: "그대로 두기", change: "바꾸기" };
export const RUN_STATE_WORD: Readonly<Record<string, string>> = {
  queued: READING_WORD.queued, running: STATE_WORD.in_progress, checking: READING_WORD.verifying,
  unverified: "검증 중", proven: "검증 통과", accepted: "검증 통과", rejected: "검증 실패", cancelled: STATE_WORD.stopped,
};

export const REPORT_WORD = {
  report: "보고서", updated: "업데이트", updatedNow: "업데이트됨",
  version: (n: number) => `v${n}`, versions: (count: number) => `버전 ${count}개`, history: "버전 기록",
  olderShown: (n: number) => `이전 버전 v${n}을 보는 중`, newest: "최신 보기", goal: "목표", close: "닫기",
  resize: "보고서 폭 조절", textSize: "글자 크기", sizeSample: "가", sizes: { s: "작게", m: "보통", l: "크게" } as const,
  missing: "보고서를 찾을 수 없음", failed: "보고서를 읽지 못함", imageOutside: "보고서 밖 그림이라 보이지 않음",
  imageFailed: "그림을 불러오지 못함", imageOpen: (caption: string) => `그림 크게 보기: ${caption}`,
  imagePrev: "이전 그림", imageNext: "다음 그림", imageCount: (n: number, of: number) => `${n} / ${of}`, image: "그림",
  blockBroken: (kind: string) => `${kind} 블록을 그리지 못함`, chart: "차트",
  chartKinds: { bar: "막대", line: "선", donut: "비율", stacked: "비율 막대" },
  diagram: "다이어그램", callout: "알림 상자", fold: "접힌 부분", unknownBlock: (name: string) => `모르는 블록 ${name}`,
  noTable: "표가 없음", noRows: "값이 있는 행이 없음", tooManySeries: (count: number) => `계열이 ${count}개: 4개까지 그림`,
  notNumber: (cell: string) => `숫자가 아닌 칸 "${cell}"`, chartKind: (kind: string) => `모르는 차트 종류 "${kind}"`,
  negativeShare: (cell: string) => `비율 차트에 음수 값 "${cell}"`, calloutKind: (kind: string) => `모르는 상자 종류 "${kind}"`,
  emptyBlock: "내용이 없음", noTitle: "제목이 없음", calloutWord: { note: "참고", decision: "결정 필요", warning: "주의" } as const,
  foldHolds: (word: string) => `안에 ${word}`, zoomIn: "확대", zoomOut: "축소", zoomFit: "맞춤", drawing: "그리는 중", total: "합계",
} as const;

export const PUSH_LINE = { ask: "결정 필요", reply: "답글", blocked: "중단됨 · 승인 필요", question: "중단됨 · 승인 필요" } as const;
export const PUSH_RECOMMEND = "추천";
export const KIND_TITLE = { code: "코드 작업", docs: "문서 작업", research: "조사", device: "기기 작업" } as const;
export const SERVICE_NAME: Readonly<Record<string, string>> = { anthropic: "Claude", openai: "ChatGPT", google: "Gemini", xai: "Grok" };
export const serviceName = (service: string) => wordIn(SERVICE_NAME, service) ?? service;

export const SOURCE_WORD: Readonly<Record<string, string>> = {
  approvals: "승인", work: "할 일", worker: "작업", metrics: "기기 상태", quota: "쿼터", usage: "사용량",
  settings: "설정", settingsHistory: "설정 기록", settingsModels: "모델", board: "현황", items: "목표", goals: "목표", cards: "작업", detail: "상세",
};

export const BANNED_WORDS = ["세션", "일꾼", "회차", "판정", "장부", "준 기다림", "멈춤", "막힘", "끝남", "끝난", "샌 것", "심박", "분째", "시간째", "일째", "작업 마침", "소식이 끊김", "오래됨", "OCX"];
export const STOP_WAIT: Readonly<Record<string, string>> = { decision: "결정 필요", feedback: "승인 필요" };
export const CODE_WORD = { copy: "복사", copied: "복사됨" } as const;
// How long a tool step took (src/kit/steps.tsx): `0.9초`.
export const stepTook = (ms: number) => `${(ms / 1000).toFixed(1)}초`;
// A step once it is over, named by what it was (src/kit/steps.tsx); STEP_WORD says the same while it runs.
export const STEP_DONE_WORD: Readonly<Record<ToolStep, string>> = {
  searching_the_web: "웹 검색", reading_a_page: "페이지 읽기", running_a_command: "명령 실행", reading_a_file: "파일 보기",
  writing_a_file: "파일 쓰기", todo_list: "할 일 정리", goal: "목표", memory: "기억 찾기", report: "보고서", asking_the_person: "질문", other: "작업",
  making_a_view: "도구 만들기", opening_a_view: "도구 열기", changing_a_view: "도구 고치기", removing_a_view: "도구 지우기",
};
export const STEP_WORD: Readonly<Record<ToolStep, string>> = {
  searching_the_web: "웹에서 찾는 중", reading_a_page: "페이지 읽는 중", running_a_command: "명령 실행 중",
  reading_a_file: "파일 보는 중", writing_a_file: "파일 쓰는 중", todo_list: "할 일 정리하는 중",
  goal: "목표로 넘기는 중", memory: "기억 찾는 중", report: "보고서 쓰는 중", asking_the_person: "물어보는 중", other: "작업 중",
  making_a_view: "도구 만드는 중", opening_a_view: "도구 여는 중", changing_a_view: "도구 고치는 중", removing_a_view: "도구 지우는 중",
};
export const NOW_WORD = { item: "다른 일을 기다리는 중", agent: "다른 에이전트를 기다리는 중", review: "검증 중", gate: "검사를 기다리는 중", time: "정한 시각을 기다리는 중" } as const;
export const DETAIL_WORD = { more: "더 보기", close: "접기" };
export const STOP_WORD = {
  why: { blocked_by_item: "다른 일 대기", failed: "실패", rejected: "실패", gate: "승인 필요", budget: "예산 초과" } as Readonly<Record<string, string>>,
  timeWait: "시각 대기", timeWaitUntil: (time: string) => `시각 대기 · ${time}`,
};
export const ROUND9_WORD = { talkWith: (name: string) => `${name} 대화` };
// Views an agent makes for a piece of work (lina#25): states of a view's parts and its few buttons.
export const VIEW_WORD = { share: "같이 쓰기", agent: "에이전트", allowRead: "읽기 허용", allowEdit: "편집 허용", revoke: "회수", canRead: "읽기", canEdit: "편집", unchecked: "확인 안 됨", fileReplaced: "파일 바뀜", goalResult: "목표 결과", notOwnerDevice: "이 기기에서는 바꿀 수 없음", shareAll: "모두 적용", shareSome: "일부만 적용", shareNone: "적용 안 됨", cannotSave: "저장할 수 없음", view: "도구", views: "도구", originals: "원본", noAccess: "권한 없음", unsupported: "미지원", all: "전체", add: "추가", save: "저장", conflict: "저장 충돌", saveFailed: "저장 실패", memo: "메모", gone: "열 수 없음" } as const;
