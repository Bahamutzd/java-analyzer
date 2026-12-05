//! Pull Up / Push Down 的测试。

use test_fixture::fixture;

fn apply(fx: &test_fixture::Fixture, change: &crate::SourceChange) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for (file_id, edits) in &change.edits {
        let file = fx
            .files
            .iter()
            .find(|file| file.file_id == *file_id)
            .expect("edit outside the fixture");
        let mut text = file.source.text(&fx.db).to_string();
        for edit in edits.iter().rev() {
            text.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        files.push((file.path.clone(), text));
    }
    files.sort();
    files
}

fn text<'a>(files: &'a [(String, String)], path: &str) -> &'a str {
    files
        .iter()
        .find(|(name, _)| name == path)
        .map(|(_, text)| text.as_str())
        .expect("expected file")
}

#[test]
fn pull_up_moves_a_method_and_the_members_it_uses() {
    let fx = fixture(
        r#"
class Animal {
}
class Dog extends Animal {
    int tail;
    int wag() { return tail; }
}
class Main {
    int run(Dog dog) { return dog.wag(); }
}
"#,
    );
    let at = position_with(&fx, "Dog");
    let info = crate::hierarchy_refactor::pull_up_info(&fx.db, at).unwrap();
    assert_eq!(info.class_name, "Dog");
    assert_eq!(info.targets[0].id, "Animal");
    assert!(info.members.iter().any(|m| m.id == "field:tail"));
    assert!(info.members.iter().any(|m| m.id == "method:wag()"));

    let choice = |id: &str| crate::HierarchyChoice {
        id: id.to_owned(),
        make_abstract: false,
    };
    let change =
        crate::hierarchy_refactor::pull_up_edit(&fx.db, at, "Animal", &[choice("method:wag()")])
            .unwrap();
    let files = apply(&fx, &change);
    let animal = text(&files, "/Main.java");
    assert!(animal.contains("int tail;"), "{animal}");
    assert!(animal.contains("int wag() { return tail; }"), "{animal}");
    let dog = animal
        .split("class Dog")
        .nth(1)
        .unwrap_or("")
        .split("class Main")
        .next()
        .unwrap_or("");
    assert!(!dog.contains("int tail;"), "{animal}");
    assert!(!dog.contains("wag()"), "{animal}");
}

fn position_with(fx: &test_fixture::Fixture, class: &str) -> crate::FilePosition {
    let file = fx.files.first().unwrap();
    let text = file.source.text(&fx.db).to_string();
    let offset = text.find(class).unwrap() as u32 + 1;
    crate::FilePosition {
        file_id: file.file_id,
        offset: syntax::TextSize::from(offset),
    }
}

#[test]
fn push_down_moves_a_method_into_every_direct_subclass() {
    let fx = fixture(
        r#"
class Animal {
    String name;
    String describe() { return name; }
}
class Dog extends Animal {}
class Cat extends Animal {}
"#,
    );
    let at = position_with(&fx, "Animal");
    let info = crate::hierarchy_refactor::push_down_info(&fx.db, at).unwrap();
    assert_eq!(info.class_name, "Animal");
    assert_eq!(info.targets.len(), 2);
    let choice = crate::HierarchyChoice {
        id: "method:describe()".to_owned(),
        make_abstract: false,
    };
    let (change, warnings) =
        crate::hierarchy_refactor::push_down_edit(&fx.db, at, &[choice]).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let files = apply(&fx, &change);
    let all = text(&files, "/Main.java");
    let base = all.split("class Dog").next().unwrap_or("");
    assert!(!base.contains("describe()"), "{all}");
    assert_eq!(
        all.matches("String describe() { return name; }").count(),
        2,
        "{all}"
    );
}

#[test]
fn push_down_warns_about_uses_that_no_longer_compile() {
    let fx = fixture(
        r#"
class Animal {
    int legs;
    String describe() { return "legs: " + legs; }
    String summary() { return describe(); }
}
class Dog extends Animal {
    String own() { return describe() + this.describe() + super.describe(); }
}
class Puppy extends Dog {
    String again() { return describe(); }
}
class Cat extends Animal {}
class Zoo {
    String show(Animal a, Dog d) { return a.describe() + d.describe(); }
}
"#,
    );
    let at = position_with(&fx, "Animal");
    let choices = [
        crate::HierarchyChoice {
            id: "method:describe()".to_owned(),
            make_abstract: false,
        },
        crate::HierarchyChoice {
            id: "field:legs".to_owned(),
            make_abstract: false,
        },
    ];
    let (_, warnings) = crate::hierarchy_refactor::push_down_edit(&fx.db, at, &choices).unwrap();
    let text = fx.files[0].source.text(&fx.db).to_string();
    let line_of = |w: &crate::HierarchyWarning| {
        let start = usize::from(w.location.range.start());
        text[..start].lines().last().unwrap_or("").trim().to_owned()
    };
    // `summary()` left in the base and `a.describe()` (static type Animal) break. The calls inside
    // Dog and Puppy, through a `Dog` variable, and `legs` inside the moved method keep compiling.
    let mut lines: Vec<String> = warnings.iter().map(line_of).collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            "String show(Animal a, Dog d) { return a.",
            "String summary() { return"
        ],
        "{warnings:?}"
    );
}

#[test]
fn push_down_can_keep_an_abstract_declaration_in_the_base() {
    let fx = fixture(
        r#"
class Animal {
    String name;
    String describe() { return name; }
}
class Dog extends Animal {}
class Cat extends Animal {}
"#,
    );
    let at = position_with(&fx, "Animal");
    let choice = crate::HierarchyChoice {
        id: "method:describe()".to_owned(),
        make_abstract: true,
    };
    let (change, warnings) =
        crate::hierarchy_refactor::push_down_edit(&fx.db, at, &[choice]).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let files = apply(&fx, &change);
    let all = text(&files, "/Main.java");
    assert!(all.contains("abstract class Animal"), "{all}");
    assert!(all.contains("abstract String describe();"), "{all}");
    assert_eq!(all.matches("@Override").count(), 2, "{all}");
}

#[test]
fn pull_up_to_an_interface_declares_it_there_and_keeps_the_body() {
    let fx = fixture(
        r#"
interface Speaker {
}
class Dog implements Speaker {
    String bark() { return "woof"; }
}
"#,
    );
    let at = position_with(&fx, "Dog");
    let choice = crate::HierarchyChoice {
        id: "method:bark()".to_owned(),
        make_abstract: false,
    };
    let change = crate::hierarchy_refactor::pull_up_edit(&fx.db, at, "Speaker", &[choice]).unwrap();
    let files = apply(&fx, &change);
    let all = text(&files, "/Main.java");
    assert!(all.contains("String bark();"), "{all}");
    assert!(all.contains("@Override"), "{all}");
    assert_eq!(
        all.matches("String bark() { return \"woof\"; }").count(),
        1,
        "{all}"
    );
}

#[test]
fn pull_up_abstract_to_a_class_makes_the_target_abstract() {
    let fx = fixture(
        r#"
class Animal {
}
class Dog extends Animal {
    String bark() { return "woof"; }
}
"#,
    );
    let at = position_with(&fx, "Dog");
    let choice = crate::HierarchyChoice {
        id: "method:bark()".to_owned(),
        make_abstract: true,
    };
    let change = crate::hierarchy_refactor::pull_up_edit(&fx.db, at, "Animal", &[choice]).unwrap();
    let files = apply(&fx, &change);
    let all = text(&files, "/Main.java");
    assert!(all.contains("abstract class Animal"), "{all}");
    assert!(all.contains("abstract String bark();"), "{all}");
    assert!(all.contains("@Override"), "{all}");
}

#[test]
fn pull_up_refuses_a_member_from_an_intermediate_class() {
    let fx = fixture(
        r#"
class Root {
}
class Middle extends Root {
    int middle;
}
class Dog extends Middle {
    int wag() { return middle; }
}
"#,
    );
    let at = position_with(&fx, "Dog");
    let choice = crate::HierarchyChoice {
        id: "method:wag()".to_owned(),
        make_abstract: false,
    };
    let error = crate::hierarchy_refactor::pull_up_edit(&fx.db, at, "Root", &[choice]).unwrap_err();
    assert!(
        error.iter().any(|message| message.contains("`middle`")),
        "{error:?}"
    );
}
