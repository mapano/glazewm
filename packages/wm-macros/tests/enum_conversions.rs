use wm_macros::{EnumFromInner, SubEnum};

#[derive(Debug, PartialEq, EnumFromInner)]
enum Message {
  Text(String),
  Count(u32),
}

#[derive(Debug, PartialEq, SubEnum)]
#[subenum(defaults, { #[derive(Debug, PartialEq)] })]
#[subenum(First, {})]
#[subenum(Second, {})]
enum Choice {
  #[subenum(First, Second)]
  Shared(u32),
  #[subenum(First)]
  FirstOnly(u32),
  #[subenum(Second)]
  SecondOnly(u32),
}

#[test]
fn inner_conversion_checks_the_variant() {
  let message = Message::from(String::from("hello"));
  assert_eq!(message, Message::Text(String::from("hello")));
  assert_eq!(String::try_from(message).ok().as_deref(), Some("hello"));
  assert!(String::try_from(Message::Count(42)).is_err());
}

#[test]
fn subenum_conversion_preserves_shared_payloads() {
  assert_eq!(Choice::from(First::FirstOnly(1)), Choice::FirstOnly(1));
  assert_eq!(
    Second::try_from(First::Shared(42)).ok(),
    Some(Second::Shared(42))
  );
  assert!(Second::try_from(First::FirstOnly(1)).is_err());
  assert!(First::try_from(Choice::SecondOnly(2)).is_err());
}
