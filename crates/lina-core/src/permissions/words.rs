//! The owner's words for an approval (lina#323): the one place that turns an approval's rule code, target and data
//! into what the push, the item detail, the glasses, the list of what waits on the owner and the chat show.

use serde::Serialize;
use serde_json::Value;

const SEP: &str = " · ";

/// Every rule code an approval names (`docs/api/talk.yaml`), in words.
const RULES: [(&str, &str); 52] = [
    ("delete_in_root", "루트 경로 삭제"),
    ("recursive_delete", "폴더째 삭제"),
    ("world_writable", "모두에게 쓰기 권한"),
    ("chown_root", "소유자를 root로 변경"),
    ("format_filesystem", "디스크 포맷"),
    ("disk_copy", "디스크 복사"),
    ("block_device", "디스크에 직접 쓰기"),
    ("sql_drop", "테이블 삭제"),
    ("sql_delete", "데이터 전체 삭제"),
    ("sql_truncate", "테이블 비우기"),
    ("system_config", "시스템 설정 변경"),
    ("system_service", "서비스 중지"),
    ("kill_all", "모든 프로세스 종료"),
    ("force_kill", "프로세스 강제 종료"),
    ("kill_by_regex", "패턴으로 프로세스 종료"),
    ("fork_bomb", "포크 폭탄"),
    ("pipe_to_shell", "받은 스크립트 실행"),
    ("process_substitution", "받은 스크립트 실행"),
    ("command_substitution", "받은 명령 실행"),
    ("cloud_metadata", "클라우드 인증 정보 읽기"),
    ("obfuscated_shell", "숨긴 명령 실행"),
    ("secret_upload", "비밀 정보 업로드"),
    ("hidden_unicode", "숨은 문자"),
    ("overwrite_system_file", "시스템 파일 덮어쓰기"),
    ("overwrite_project_config", "프로젝트 설정 덮어쓰기"),
    ("xargs_rm", "여러 파일 삭제"),
    ("find_exec_rm", "찾은 파일 삭제"),
    ("find_dynamic", "찾기 명령의 변수 옵션"),
    ("find_delete", "찾은 파일 삭제"),
    ("dynamic_exec", "변수로 정한 프로그램 실행"),
    ("kill_expansion", "찾은 프로세스 종료"),
    ("copy_system_config", "시스템 설정에 파일 넣기"),
    ("sensitive_path", "인증 파일에 파일 넣기"),
    ("edit_sensitive", "인증 파일 수정"),
    ("edit_system_config", "시스템 설정 수정"),
    ("shell_heredoc", "셸 스크립트 실행"),
    ("git_reset_hard", "Git 변경 사항 버리기"),
    ("git_force_push", "Git 강제 푸시"),
    ("git_remote_delete", "원격 브랜치 삭제"),
    ("repo_delete", "저장소 삭제"),
    ("cloud_delete", "클라우드에서 삭제"),
    ("data_send", "이 기계의 내용을 주소로 보내기"),
    ("package_publish", "패키지 공개 배포"),
    ("remote_copy", "다른 기계로 복사"),
    ("git_clean", "Git 추적 안 된 파일 삭제"),
    ("git_branch_force", "Git 브랜치 강제 삭제"),
    ("chmod_execute", "실행 권한 주고 실행"),
    ("sudo_privilege", "관리자 권한"),
    ("package_uninstall", "패키지 제거"),
    ("mail_send", "메일 보내기"),
    ("secret_delete", "비밀 정보 삭제"),
    ("secret_share", "비밀 정보 공유"),
];

/// An approval in the owner's words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Words {
    /// What is to be done (`비밀 정보 삭제`); the target itself when the rule has no words.
    pub action: String,
    /// What it is done to: the item's own title (a secret's name, a mail's subject), else the command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// `about` is a command, drawn as code.
    pub command: bool,
    /// The rest the owner judges by: other rules granted with it, the vault, the addresses, how long a link lasts.
    pub beside: Vec<String>,
    /// All of it on one line, the same on every surface that shows the approval.
    pub text: String,
}

pub fn rule(code: &str) -> Option<&'static str> {
    RULES.iter().find(|(c, _)| *c == code).map(|(_, w)| *w)
}

/// The words of an approval to-do's `approval` (`{target, code?, data?}`), or of a history entry's same fields.
pub fn of_approval(approval: &Value) -> Option<Words> {
    let target = approval["target"].as_str()?;
    Some(words(approval["code"].as_str(), target, &approval["data"]))
}

pub fn words(code: Option<&str>, target: &str, data: &Value) -> Words {
    let text = |key: &str| data[key].as_str().filter(|s| !s.is_empty());
    let rule = code.and_then(rule);
    let title = text("title");
    let about = rule.map(|_| title.unwrap_or(target).to_owned());
    let command = about.is_some() && title.is_none();
    let mut beside: Vec<String> = text("vault").map(str::to_owned).into_iter().collect();
    let addresses: Vec<&str> = data["addresses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !addresses.is_empty() {
        beside.push(addresses.join(", "));
    }
    if let Some(seconds) = data["expires_in"].as_f64().filter(|s| *s > 0.0) {
        beside.push(format!("{} 유효", span(seconds)));
    }
    if data["once"] == true {
        beside.push("한 번만 열림".to_owned());
    }
    let action = rule.unwrap_or(target).to_owned();
    let text = [Some(action.as_str()), about.as_deref()]
        .into_iter()
        .flatten()
        .chain(beside.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(SEP);
    Words {
        action,
        about,
        command,
        beside,
        text,
    }
}

/// How long a link lasts: whole days, else hours, else minutes.
fn span(seconds: f64) -> String {
    const MIN: f64 = 60.0;
    const HOUR: f64 = 3600.0;
    const DAY: f64 = 86_400.0;
    if seconds >= DAY && seconds % DAY == 0.0 {
        format!("{}일", seconds / DAY)
    } else if seconds >= HOUR {
        format!("{}시간", (seconds / HOUR).round())
    } else {
        format!("{}분", (seconds / MIN).round().max(1.0))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{RULES, of_approval, rule};

    #[test]
    fn a_secret_share_names_the_action_the_secret_and_what_the_owner_judges_by() {
        let shared = json!({"target": "Bank login", "code": "secret_share", "data": {"title": "Bank login", "vault": "Family",
            "addresses": ["mom@example.com", "dad@example.com"], "expires_in": 3600, "once": true}});
        let w = of_approval(&shared).unwrap();
        assert_eq!(
            w.text,
            "비밀 정보 공유 · Bank login · Family · mom@example.com, dad@example.com · 1시간 유효 · 한 번만 열림"
        );
        assert_eq!(
            (w.action.as_str(), w.about.as_deref(), w.command),
            ("비밀 정보 공유", Some("Bank login"), false)
        );
    }

    #[test]
    fn a_command_names_the_rule_and_the_command() {
        let w =
            of_approval(&json!({"target": "rm -rf build/", "code": "recursive_delete"})).unwrap();
        assert_eq!(
            (w.text.as_str(), w.command),
            ("폴더째 삭제 · rm -rf build/", true)
        );
        let ssh = json!({"target": "ssh box 'rm -rf /srv/old'", "code": "recursive_delete"});
        assert_eq!(
            of_approval(&ssh).unwrap().text,
            "폴더째 삭제 · ssh box 'rm -rf /srv/old'"
        );
    }

    #[test]
    fn a_rule_with_no_words_reads_as_its_target() {
        let w = of_approval(&json!({"target": "Send the draft", "code": "not_a_rule"})).unwrap();
        assert_eq!((w.text.as_str(), w.about), ("Send the draft", None));
        assert!(of_approval(&json!({"code": "secret_delete"})).is_none());
    }

    #[test]
    fn the_app_fixtures_say_what_the_core_says() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../../../app/src/fixtures/approvals.json"))
                .unwrap();
        for (name, fixture) in fixtures.as_object().unwrap() {
            let words = serde_json::to_value(of_approval(fixture).unwrap()).unwrap();
            assert_eq!(words, fixture["words"], "{name}");
        }
    }

    #[test]
    fn every_rule_code_of_the_talk_contract_has_words() {
        let contract = include_str!("../../../../docs/api/talk.yaml");
        let enum_at = contract
            .find("code: {type: string, enum: [")
            .expect("the contract lists the rule codes");
        let listed = &contract[enum_at..];
        let codes: Vec<&str> = listed[listed.find('[').unwrap() + 1..listed.find(']').unwrap()]
            .split(", ")
            .collect();
        assert_eq!(codes.len(), RULES.len());
        assert!(codes.iter().all(|c| rule(c).is_some()), "{codes:?}");
    }
}
