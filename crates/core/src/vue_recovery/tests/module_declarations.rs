use super::*;

const TWO_COMPONENTS: &str = r#"
import { defineComponent, openBlock, createElementBlock, toDisplayString } from "vue";
import { format } from "./dates.js";

const locale = "en";
function formatDay(day) {
    return format(day, locale);
}
function formatPrice(price) {
    return price.toFixed(2);
}

export const DayLabel = defineComponent({
    __name: "DayLabel",
    props: { day: Date },
    setup(props) {
        const format = useFormat();
        return (_ctx, _cache) => (openBlock(), createElementBlock("p", { class: format.name }, toDisplayString(formatDay(props.day)), 3));
    }
});
export const PriceLabel = defineComponent({
    __name: "PriceLabel",
    props: { price: Number },
    setup(props) {
        return (_ctx, _cache) => (openBlock(), createElementBlock("p", null, toDisplayString(formatPrice(props.price)), 1));
    }
});
"#;

#[test]
fn prepares_only_the_module_declarations_that_a_component_uses() {
    let names = GLOBALS.set(&Default::default(), || {
        let cm: Lrc<SourceMap> = Default::default();
        let mut module = parse_module(TWO_COMPONENTS, cm.clone()).unwrap();
        module.visit_mut_with(&mut resolver(Mark::new(), Mark::new(), false));
        let mut ctx = collect_context(&module, cm, HashMap::default(), HashMap::default());
        ctx.module_declarations = Lrc::new(ModuleDeclarations::new(&module, &ctx));
        let root = VueNode::Interpolation(VueExpr::new("formatDay(day)"));
        let seeds = ModuleDeclarationSeeds::new(&ctx, &VueTemplateUsage::new(&root));
        collect_script_local_bindings(&mut ctx, seeds).unwrap();
        ctx.script_local_bindings
            .into_iter()
            .flat_map(|declaration| declaration.bindings)
            .collect::<Vec<_>>()
    });

    assert_eq!(names, test_atoms(&["locale", "formatDay"]));
}

#[test]
fn each_component_gets_its_own_module_declarations() {
    let recovered = recover_vue_sfcs_from_js(TWO_COMPONENTS, VueSfcRecoveryOptions::default())
        .unwrap()
        .into_iter()
        .map(|recovered| recovered.sfc.print())
        .collect::<Vec<_>>();
    let [day, price] = recovered.as_slice() else {
        panic!("expected two components, got {recovered:#?}");
    };

    // `format` is a constant of the component, so the import gets another name.
    assert!(
        day.contains(r#"import { format as format_1 } from "./dates.js";"#)
            && day.contains("return format_1(day, locale);")
            && day.contains("const format = useFormat();")
            && !day.contains("formatPrice"),
        "{day}"
    );
    assert!(
        price.contains("function formatPrice(price)")
            && !price.contains("format_1")
            && !price.contains("formatDay")
            && !price.contains("locale"),
        "{price}"
    );
}
