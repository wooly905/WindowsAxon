use crate::{READ, ToolSet, json_result};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct Args {
    expression: String,
}

pub(crate) fn register(set: &mut ToolSet) {
    set.sync(
        "calc_evaluate",
        "Evaluate arithmetic with +, -, *, /, %, ^ and parentheses.",
        READ,
        |args: Args| json_result(evaluate(&args.expression)?),
    );
}

fn evaluate(expression: &str) -> Result<f64, String> {
    if expression.encode_utf16().count() > 512 {
        return Err("Expression is too long.".into());
    }
    let mut parser = Parser(expression);
    let result = parser.expression(0)?;
    if !parser.0.trim().is_empty() {
        return Err("Invalid arithmetic expression.".into());
    }
    if !result.is_finite() {
        return Err("Result is not finite.".into());
    }
    Ok(result)
}

struct Parser<'a>(&'a str);

impl Parser<'_> {
    fn expression(&mut self, min_priority: u8) -> Result<f64, String> {
        self.0 = self.0.trim_start();
        let mut value = match self.0.as_bytes().first().copied() {
            Some(b'+' | b'-') => {
                let negative = self.0.starts_with('-');
                self.0 = &self.0[1..];
                let signed = self.expression(5)?;
                if negative { -signed } else { signed }
            }
            Some(b'(') => {
                self.0 = &self.0[1..];
                let value = self.expression(0)?;
                self.0 = self
                    .0
                    .trim_start()
                    .strip_prefix(')')
                    .ok_or("Missing closing parenthesis.")?;
                value
            }
            _ => {
                let length = self
                    .0
                    .bytes()
                    .take_while(|byte| byte.is_ascii_digit() || *byte == b'.')
                    .count();
                let number = self.0[..length]
                    .parse::<f64>()
                    .map_err(|_| "Expected a number.")?;
                self.0 = &self.0[length..];
                number
            }
        };
        loop {
            self.0 = self.0.trim_start();
            let Some(op) = self.0.as_bytes().first().copied() else {
                break;
            };
            let (left, right) = match op {
                b'+' | b'-' => (1, 2),
                b'*' | b'/' | b'%' => (3, 4),
                b'^' => (6, 5),
                _ => break,
            };
            if left < min_priority {
                break;
            }
            self.0 = &self.0[1..];
            let other = self.expression(right)?;
            value = match op {
                b'+' => value + other,
                b'-' => value - other,
                b'*' => value * other,
                b'/' => value / other,
                b'%' => value % other,
                b'^' => value.powf(other),
                _ => unreachable!(),
            };
        }
        Ok(value)
    }
}
