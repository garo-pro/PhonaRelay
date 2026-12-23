//! Cutting a voice's model into its two halves.
//!
//! A Piper model first turns phonemes into latent frames (the encoder) and then the
//! frames into audio (the decoder). As two models, the decoder can run window by
//! window, so the beginning of a sentence is ready long before its end, and each half
//! can run where it is fastest. The parts of the model are copied unchanged, so
//! both halves together compute exactly what the whole model does.
//!
//! Only the few fields of the ONNX format that matter here are read; everything else
//! is passed through.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, bail, ensure};

/// The two halves as ONNX files.
pub struct SplitModel {
    /// Same inputs as the whole model, with the latent frames as only output.
    pub encoder: Vec<u8>,
    /// The latent frames, and the speaker for voices with several, to audio.
    pub decoder: Vec<u8>,
}

// Field numbers of the ONNX messages.
const MODEL_GRAPH: u32 = 7;
const GRAPH_NODE: u32 = 1;
const GRAPH_INITIALIZER: u32 = 5;
const GRAPH_INPUT: u32 = 11;
const GRAPH_OUTPUT: u32 = 12;
const GRAPH_VALUE_INFO: u32 = 13;
const NODE_INPUT: u32 = 1;
const NODE_OUTPUT: u32 = 2;
const NODE_NAME: u32 = 3;
const NODE_OP_TYPE: u32 = 4;
const NODE_ATTRIBUTE: u32 = 5;
const ATTRIBUTE_GRAPH: u32 = 6;
const ATTRIBUTE_GRAPHS: u32 = 11;
const TENSOR_DIMS: u32 = 1;
const TENSOR_DATA_TYPE: u32 = 2;
const TENSOR_NAME: u32 = 8;
const VALUE_NAME: u32 = 1;

/// The weights of the decoder's first layer.
const DECODER_WEIGHT: &str = "dec.conv_pre.weight";

/// One field of a protobuf message.
struct Field<'a> {
    number: u32,
    /// The value of a number field, 0 for others.
    varint: u64,
    /// The content of a string, bytes or message field, empty for others.
    bytes: &'a [u8],
    /// The field as it is in the file.
    raw: &'a [u8],
}

fn read_varint(data: &mut &[u8]) -> anyhow::Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = data.split_first().context("the model file ends too early")?;
        *data = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    bail!("the model file has an invalid number")
}

fn take<'a>(data: &mut &'a [u8], len: u64) -> anyhow::Result<&'a [u8]> {
    let (taken, rest) = usize::try_from(len)
        .ok()
        .and_then(|len| data.split_at_checked(len))
        .context("the model file ends too early")?;
    *data = rest;
    Ok(taken)
}

fn fields(mut data: &[u8]) -> anyhow::Result<Vec<Field<'_>>> {
    let mut result = Vec::new();
    while !data.is_empty() {
        let start = data;
        let key = read_varint(&mut data)?;
        let (mut varint, mut bytes) = (0, &[][..]);
        match key & 7 {
            0 => varint = read_varint(&mut data)?,
            1 => drop(take(&mut data, 8)?),
            2 => {
                let len = read_varint(&mut data)?;
                bytes = take(&mut data, len)?;
            }
            5 => drop(take(&mut data, 4)?),
            other => bail!("the model file has an unknown field type {other}"),
        }
        result.push(Field {
            number: u32::try_from(key >> 3)?,
            varint,
            bytes,
            raw: &start[..start.len() - data.len()],
        });
    }
    Ok(result)
}

fn text(bytes: &[u8]) -> anyhow::Result<&str> {
    Ok(std::str::from_utf8(bytes)?)
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn write_number(out: &mut Vec<u8>, number: u32, value: u64) {
    write_varint(out, u64::from(number) << 3);
    write_varint(out, value);
}

fn write_bytes(out: &mut Vec<u8>, number: u32, bytes: &[u8]) {
    write_varint(out, u64::from(number) << 3 | 2);
    write_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

struct Node<'a> {
    /// Including everything that graphs inside of the node use from outside.
    inputs: Vec<&'a str>,
    outputs: Vec<&'a str>,
    raw: &'a [u8],
}

/// Collects the names a node uses, also in the graphs of its attributes (`If`, `Loop`).
fn node_inputs<'a>(node: &[Field<'a>], inputs: &mut Vec<&'a str>) -> anyhow::Result<()> {
    for field in node {
        match field.number {
            NODE_INPUT if !field.bytes.is_empty() => inputs.push(text(field.bytes)?),
            NODE_ATTRIBUTE => {
                for graph in fields(field.bytes)?
                    .iter()
                    .filter(|f| matches!(f.number, ATTRIBUTE_GRAPH | ATTRIBUTE_GRAPHS))
                {
                    for inner in fields(graph.bytes)? {
                        match inner.number {
                            GRAPH_NODE => node_inputs(&fields(inner.bytes)?, inputs)?,
                            // An outer value can also be a result right away.
                            GRAPH_OUTPUT => inputs.push(name_of(inner.bytes, VALUE_NAME)?),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn name_of(message: &[u8], number: u32) -> anyhow::Result<&str> {
    fields(message)?
        .iter()
        .find(|f| f.number == number)
        .map_or(Ok(""), |f| text(f.bytes))
}

/// A named part of the graph: an initializer, input, output or value description.
struct Named<'a> {
    name: &'a str,
    content: &'a [u8],
}

/// Describes the latent frames: a tensor of batch, channels and frames.
fn latent_info(name: &str, element_type: u64, channels: u64) -> Vec<u8> {
    let mut shape = Vec::new();
    for (value, param) in [(1, ""), (channels, ""), (0, "frames")] {
        let mut dim = Vec::new();
        if param.is_empty() {
            write_number(&mut dim, 1, value);
        } else {
            write_bytes(&mut dim, 2, param.as_bytes());
        }
        write_bytes(&mut shape, 1, &dim);
    }
    let mut tensor = Vec::new();
    write_number(&mut tensor, 1, element_type);
    write_bytes(&mut tensor, 2, &shape);
    let mut kind = Vec::new();
    write_bytes(&mut kind, 1, &tensor);
    let mut info = Vec::new();
    write_bytes(&mut info, VALUE_NAME, name.as_bytes());
    write_bytes(&mut info, 2, &kind);
    info
}

/// Cuts a voice's model. Fails for models that are built differently than Piper's.
pub fn split(model: &[u8]) -> anyhow::Result<SplitModel> {
    let model = fields(model)?;
    let graph = model
        .iter()
        .find(|f| f.number == MODEL_GRAPH)
        .context("the model has no graph")?;
    let graph = fields(graph.bytes)?;

    let mut nodes = Vec::new();
    let mut latent = None;
    let mut initializers = Vec::new();
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for field in &graph {
        match field.number {
            GRAPH_NODE => {
                let node = fields(field.bytes)?;
                let mut names = Vec::new();
                node_inputs(&node, &mut names)?;
                let string = |number| {
                    node.iter()
                        .find(|f| f.number == number)
                        .map_or(Ok(""), |f| text(f.bytes))
                };
                if string(NODE_OP_TYPE)? == "Conv"
                    && (names.contains(&DECODER_WEIGHT) || string(NODE_NAME)? == "/dec/conv_pre/Conv")
                {
                    latent = names.first().copied().zip(names.get(1).copied());
                }
                nodes.push(Node {
                    inputs: names,
                    outputs: node
                        .iter()
                        .filter(|f| f.number == NODE_OUTPUT && !f.bytes.is_empty())
                        .map(|f| text(f.bytes))
                        .collect::<anyhow::Result<_>>()?,
                    raw: field.raw,
                });
            }
            GRAPH_INITIALIZER => initializers.push(Named {
                name: name_of(field.bytes, TENSOR_NAME)?,
                content: field.bytes,
            }),
            GRAPH_INPUT | GRAPH_OUTPUT => {
                let named = Named {
                    name: name_of(field.bytes, VALUE_NAME)?,
                    content: field.bytes,
                };
                if field.number == GRAPH_INPUT {
                    inputs.push(named);
                } else {
                    outputs.push(named);
                }
            }
            _ => {}
        }
    }

    let (latent, weight) = latent.context("the decoder was not found")?;
    let weight = initializers
        .iter()
        .find(|i| i.name == weight)
        .context("the decoder's weights were not found")?;
    let weight = fields(weight.content)?;
    let element_type = weight
        .iter()
        .find(|f| f.number == TENSOR_DATA_TYPE)
        .context("the decoder's weights have no type")?
        .varint;
    // [output channels, input channels, width], packed or one by one.
    let mut dims = Vec::new();
    for field in weight.iter().filter(|f| f.number == TENSOR_DIMS) {
        let mut packed = field.bytes;
        if packed.is_empty() {
            dims.push(field.varint);
        }
        while !packed.is_empty() {
            dims.push(read_varint(&mut packed)?);
        }
    }
    let channels = *dims.get(1).context("the decoder's weights have no shape")?;
    let audio = outputs.first().context("the model has no output")?;
    let latent_info = latent_info(latent, element_type, channels);

    let producers: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .flat_map(|(i, n)| n.outputs.iter().map(move |o| (*o, i)))
        .collect();

    let half = |result: &str, given: Option<&str>, output: &[u8]| -> anyhow::Result<(Vec<u8>, HashSet<&str>)> {
        // Everything the result depends on.
        let mut used = HashSet::new();
        let mut keep = vec![false; nodes.len()];
        let mut open = vec![result];
        while let Some(name) = open.pop() {
            if let Some(&i) = producers.get(name)
                && !keep[i]
            {
                keep[i] = true;
                for &input in &nodes[i].inputs {
                    if used.insert(input) && Some(input) != given {
                        open.push(input);
                    }
                }
            }
        }
        let mut out = Vec::new();
        for field in &graph {
            // What the values in between look like is not needed.
            if !matches!(
                field.number,
                GRAPH_NODE | GRAPH_INITIALIZER | GRAPH_INPUT | GRAPH_OUTPUT | GRAPH_VALUE_INFO
            ) {
                out.extend_from_slice(field.raw);
            }
        }
        for (node, _) in nodes.iter().zip(&keep).filter(|(_, keep)| **keep) {
            out.extend_from_slice(node.raw);
        }
        for initializer in initializers.iter().filter(|i| used.contains(i.name)) {
            write_bytes(&mut out, GRAPH_INITIALIZER, initializer.content);
        }
        if given.is_some() {
            write_bytes(&mut out, GRAPH_INPUT, &latent_info);
        }
        for input in &inputs {
            if given.is_none() || used.contains(input.name) {
                write_bytes(&mut out, GRAPH_INPUT, input.content);
            }
        }
        write_bytes(&mut out, GRAPH_OUTPUT, output);

        let mut file = Vec::with_capacity(out.len() + 1024);
        for field in &model {
            if field.number == MODEL_GRAPH {
                write_bytes(&mut file, MODEL_GRAPH, &out);
            } else {
                file.extend_from_slice(field.raw);
            }
        }
        Ok((file, used))
    };

    let (encoder, _) = half(latent, None, &latent_info)?;
    let (decoder, used) = half(audio.name, Some(latent), audio.content)?;
    ensure!(
        inputs.iter().all(|i| i.name == "sid" || !used.contains(i.name)),
        "the decoder needs more than the latent frames"
    );
    Ok(SplitModel { encoder, decoder })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(parts: &[(u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (number, bytes) in parts {
            write_bytes(&mut out, *number, bytes);
        }
        out
    }

    fn node(op: &str, inputs: &[&str], output: &str) -> Vec<u8> {
        let mut parts: Vec<(u32, &[u8])> = inputs.iter().map(|i| (NODE_INPUT, i.as_bytes())).collect();
        parts.push((NODE_OUTPUT, output.as_bytes()));
        parts.push((NODE_OP_TYPE, op.as_bytes()));
        message(&parts)
    }

    fn tensor(name: &str, dims: &[u64]) -> Vec<u8> {
        let mut out = Vec::new();
        for dim in dims {
            write_number(&mut out, TENSOR_DIMS, *dim);
        }
        write_number(&mut out, TENSOR_DATA_TYPE, 1);
        write_bytes(&mut out, TENSOR_NAME, name.as_bytes());
        out
    }

    /// A model shaped like Piper's: ids and speaker to `z`, `z` and speaker to audio.
    fn model(decoder_input: &str) -> Vec<u8> {
        let value = |name: &str| message(&[(VALUE_NAME, name.as_bytes())]);
        // `z` depends on "shared" only through the graph of an `If`.
        let branch = message(&[(GRAPH_NODE, &node("Mul", &["ids", "shared"], "inner"))]);
        let mut choice = node("If", &["condition"], "latent");
        write_bytes(&mut choice, NODE_ATTRIBUTE, &message(&[(ATTRIBUTE_GRAPH, &branch)]));
        let graph = message(&[
            (GRAPH_NODE, &node("Embed", &["input", "encoder.weight"], "ids")),
            (GRAPH_NODE, &node("Constant", &[], "condition")),
            (GRAPH_NODE, &node("Constant", &[], "shared")),
            (GRAPH_NODE, &choice),
            (GRAPH_NODE, &node("Conv", &["latent", DECODER_WEIGHT], "first")),
            (GRAPH_NODE, &node("Add", &["first", "shared"], "second")),
            (GRAPH_NODE, &node("Add", &["second", decoder_input], "audio")),
            (GRAPH_INITIALIZER, &tensor("encoder.weight", &[4])),
            (GRAPH_INITIALIZER, &tensor(DECODER_WEIGHT, &[512, 192, 7])),
            (GRAPH_INPUT, &value("input")),
            (GRAPH_INPUT, &value("sid")),
            (GRAPH_OUTPUT, &value("audio")),
        ]);
        let mut out = Vec::new();
        write_number(&mut out, 1, 8);
        write_bytes(&mut out, MODEL_GRAPH, &graph);
        out
    }

    /// Outputs of the nodes, then names of the weights, inputs and outputs.
    fn describe(model: &[u8]) -> [Vec<String>; 4] {
        let model = fields(model).unwrap();
        assert_eq!((model[0].number, model[0].varint), (1, 8));
        let graph = fields(model[1].bytes).unwrap();
        [
            (GRAPH_NODE, NODE_OUTPUT),
            (GRAPH_INITIALIZER, TENSOR_NAME),
            (GRAPH_INPUT, VALUE_NAME),
            (GRAPH_OUTPUT, VALUE_NAME),
        ]
        .map(|(field, name)| {
            graph
                .iter()
                .filter(|f| f.number == field)
                .map(|f| name_of(f.bytes, name).unwrap().to_string())
                .collect()
        })
    }

    #[test]
    fn each_half_gets_what_it_needs() {
        let halves = split(&model("sid")).unwrap();
        assert_eq!(
            describe(&halves.encoder),
            [
                vec!["ids", "condition", "shared", "latent"],
                vec!["encoder.weight"],
                vec!["input", "sid"],
                vec!["latent"],
            ]
        );
        assert_eq!(
            describe(&halves.decoder),
            [
                vec!["shared", "first", "second", "audio"],
                vec![DECODER_WEIGHT],
                vec!["latent", "sid"],
                vec!["audio"],
            ]
        );
    }

    #[test]
    fn other_models_are_refused() {
        assert!(split(&model("input")).is_err());
        assert!(split(b"not a model").is_err());
        assert!(split(&[]).is_err());
        let whole = model("sid");
        assert!(split(&whole[..whole.len() - 5]).is_err());
    }
}
