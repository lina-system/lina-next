//! Desk notice request and fallback sentence (lina#581): a run's files that the Desk does not hold yet.

use serde_json::Value;

use super::tool_notice::field;
use crate::voice::checks::{Language, language};

pub(crate) const ASKING: &str = "Write one sentence for the person in the language of the reference. When the \
    reference is empty, write in English. Say that the files of the named work are not saved to the Desk yet, and \
    why; they are kept and saved once that is put right. Reply with that sentence alone.";

pub(crate) fn request(data: &Value, reference: &str) -> String {
    format!(
        "reference: {reference}\nfiles of: {}\nnot saved to the Desk yet: {}",
        field(data, "task"),
        field(data, "cause")
    )
}

pub(crate) fn sentence(data: &Value, reference: &str) -> String {
    let (task, cause) = (field(data, "task"), field(data, "cause"));
    match language(reference) {
        Language::English => format!("The files of {task} are not saved to the Desk yet: {cause}."),
        Language::Korean => format!("{task}의 파일을 아직 데스크에 저장하지 못했습니다: {cause}."),
        Language::Spanish => {
            format!("Los archivos de {task} aún no están guardados en el Desk: {cause}.")
        }
        Language::Russian => format!("Файлы задачи «{task}» ещё не сохранены в Desk: {cause}."),
        Language::Japanese => {
            format!("{task}のファイルはまだデスクに保存されていません: {cause}。")
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{request, sentence};

    #[test]
    fn the_request_and_the_sentence_name_the_work_and_the_cause_in_the_references_language() {
        let data =
            json!({"run": "r", "task": "Write it", "cause": "git push: no space left on device"});
        assert_eq!(
            request(&data, "기차표"),
            "reference: 기차표\nfiles of: Write it\nnot saved to the Desk yet: git push: no space left on device"
        );
        for (reference, said) in [
            (
                "",
                "The files of Write it are not saved to the Desk yet: git push: no space left on device.",
            ),
            (
                "기차표",
                "Write it의 파일을 아직 데스크에 저장하지 못했습니다: git push: no space left on device.",
            ),
            (
                "Quiero la casa",
                "Los archivos de Write it aún no están guardados en el Desk: git push: no space left on device.",
            ),
            (
                "привет",
                "Файлы задачи «Write it» ещё не сохранены в Desk: git push: no space left on device.",
            ),
            (
                "これは",
                "Write itのファイルはまだデスクに保存されていません: git push: no space left on device。",
            ),
        ] {
            assert_eq!(sentence(&data, reference), said);
        }
    }
}
