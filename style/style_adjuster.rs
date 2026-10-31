/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A struct to encapsulate all the style fixups and flags propagations
//! a computed style needs in order for it to adhere to the CSS spec.

use crate::computed_value_flags::ComputedValueFlags;
use crate::dom::TElement;
use crate::logical_geometry::PhysicalSide;
#[cfg(feature = "gecko")]
use crate::properties::LonghandId;
use crate::properties::longhands::display::computed_value::T as Display;
use crate::properties::longhands::float::computed_value::T as Float;
use crate::properties::longhands::position::computed_value::T as Position;
#[cfg(feature = "gecko")]
use crate::properties::longhands::{
    contain::computed_value::T as Contain, container_type::computed_value::T as ContainerType,
    content_visibility::computed_value::T as ContentVisibility,
};
use crate::properties::{ComputedValues, LonghandIdSet, StyleBuilder};
use crate::values::computed::Isolation;
use crate::values::computed::position::{
    PositionTryFallbacksTryTactic, PositionTryFallbacksTryTacticKeyword, TryTacticAdjustment,
};
use crate::values::specified::align::AlignFlags;
use crate::values::specified::box_::DisplayInside;

/// A struct that implements all the adjustment methods.
///
/// NOTE(emilio): If new adjustments are introduced that depend on reset
/// properties of the parent, you may need tweaking the
/// `ChildCascadeRequirement` code in `matching.rs`.
///
/// NOTE(emilio): Also, if new adjustments are introduced that break the
/// following invariant:
///
///   Given same tag name, namespace, rules and parent style, two elements would
///   end up with exactly the same style.
///
/// Then you need to adjust the lookup_by_rules conditions in the sharing cache.
pub struct StyleAdjuster<'a, 'b: 'a> {
    style: &'a mut StyleBuilder<'b>,
}

fn is_topmost_svg_svg_element<E>(e: E) -> bool
where
    E: TElement,
{
    debug_assert!(e.is_svg_element());
    if e.local_name() != &*atom!("svg") {
        return false;
    }

    let parent = match e.traversal_parent() {
        Some(n) => n,
        None => return true,
    };

    if !parent.is_svg_element() {
        return true;
    }

    parent.local_name() == &*atom!("foreignObject")
}

// https://drafts.csswg.org/css-display/#unbox
fn is_effective_display_none_for_display_contents<E>(element: E) -> bool
where
    E: TElement,
{
    use crate::Atom;

    const SPECIAL_HTML_ELEMENTS: [Atom; 16] = [
        atom!("br"),
        atom!("wbr"),
        atom!("meter"),
        atom!("progress"),
        atom!("canvas"),
        atom!("embed"),
        atom!("object"),
        atom!("audio"),
        atom!("iframe"),
        atom!("img"),
        atom!("video"),
        atom!("frame"),
        atom!("frameset"),
        atom!("input"),
        atom!("textarea"),
        atom!("select"),
    ];

    // https://drafts.csswg.org/css-display/#unbox-svg
    //
    // There's a note about "Unknown elements", but there's not a good way to
    // know what that means, or to get that information from here, and no other
    // UA implements this either.
    const SPECIAL_SVG_ELEMENTS: [Atom; 6] = [
        atom!("svg"),
        atom!("a"),
        atom!("g"),
        atom!("use"),
        atom!("tspan"),
        atom!("textPath"),
    ];

    // https://drafts.csswg.org/css-display/#unbox-html
    if element.is_html_element() {
        let local_name = element.local_name();
        return SPECIAL_HTML_ELEMENTS
            .iter()
            .any(|name| &**name == local_name);
    }

    // https://drafts.csswg.org/css-display/#unbox-svg
    if element.is_svg_element() {
        if is_topmost_svg_svg_element(element) {
            return true;
        }
        let local_name = element.local_name();
        return !SPECIAL_SVG_ELEMENTS
            .iter()
            .any(|name| &**name == local_name);
    }

    // https://drafts.csswg.org/css-display/#unbox-mathml
    if element.is_mathml_element() {
        return true;
    }

    false
}

impl<'a, 'b: 'a> StyleAdjuster<'a, 'b> {
    /// Trivially constructs a new StyleAdjuster.
    #[inline]
    pub fn new(style: &'a mut StyleBuilder<'b>) -> Self {
        StyleAdjuster { style }
    }

    /// <https://fullscreen.spec.whatwg.org/#new-stacking-layer>
    ///
    ///    Any position value other than 'absolute' and 'fixed' are
    ///    computed to 'absolute' if the element is in a top layer.
    ///
    fn adjust_for_top_layer(&mut self) {
        if !self.style.in_top_layer() {
            return;
        }
        if !self.style.is_absolutely_positioned() {
            self.style.mutate_box().set_position(Position::Absolute);
        }
        if self.style.get_box().get_display().is_contents() {
            self.style.mutate_box().set_display(Display::Block);
        }
    }

    /// -webkit-box with line-clamp and vertical orientation gets turned into
    /// flow-root at computed-value time.
    ///
    /// This makes the element not be a flex container, with all that it
    /// implies, but it should be safe. It matches blink, see
    /// https://bugzilla.mozilla.org/show_bug.cgi?id=1786147#c10
    fn adjust_for_webkit_line_clamp(&mut self) {
        use crate::properties::longhands::_moz_box_orient::computed_value::T as BoxOrient;
        use crate::values::specified::box_::DisplayOutside;
        let box_style = self.style.get_box();
        #[cfg(feature = "gecko")]
        if box_style.get_line_clamp().is_none() {
            return;
        }
        #[cfg(feature = "servo")]
        if *box_style.get_continue_() == crate::values::computed::Continue::Normal {
            return;
        }

        let disp = *box_style.get_display();
        if disp.inside() != DisplayInside::WebkitBox
            || *self.style.get_xul().get__moz_box_orient() != BoxOrient::Vertical
        {
            return;
        }
        let new_display = if disp.outside() == DisplayOutside::Block {
            Display::FlowRoot
        } else {
            debug_assert_eq!(disp.outside(), DisplayOutside::Inline);
            Display::InlineBlock
        };
        self.style
            .mutate_box()
            .set_adjusted_display(new_display, false);
    }

    /// CSS 2.1 section 9.7:
    ///
    ///    If 'position' has the value 'absolute' or 'fixed', [...] the computed
    ///    value of 'float' is 'none'.
    ///
    fn adjust_for_position(&mut self) {
        if self.style.is_absolutely_positioned() && self.style.is_floating() {
            self.style.mutate_box().set_float(Float::None);
        }
    }

    /// The anchor functions of a box that is not absolutely positioned compute to their fallback,
    /// or make their declaration invalid at computed-value time.
    /// <https://drafts.csswg.org/css-anchor-position-1/#anchor-valid>
    #[cfg(feature = "servo")]
    fn adjust_for_anchor_functions(&mut self) {
        struct Unresolvable;
        impl AnchorResolver for Unresolvable {
            fn anchor(
                &mut self,
                _: &TreeScoped<DashedIdent>,
                _: &AnchorSide,
                _: PhysicalSide,
            ) -> Option<Length> {
                None
            }
            fn anchor_size(
                &mut self,
                _: &TreeScoped<DashedIdent>,
                _: AnchorSizeKeyword,
                _: PhysicalAxis,
            ) -> Option<Length> {
                None
            }
        }
        if !self.style.is_absolutely_positioned()
            && has_anchor_functions(self.style.get_position(), self.style.get_margin())
        {
            resolve_anchor_functions(self.style, &mut Unresolvable);
        }
    }

    /// Whether we should skip any item-based display property blockification on
    /// this element.
    fn skip_item_display_fixup<E>(&self, element: Option<E>) -> bool
    where
        E: TElement,
    {
        if let Some(pseudo) = self.style.pseudo {
            return pseudo.skip_item_display_fixup();
        }

        element.is_some_and(|e| e.skip_item_display_fixup())
    }

    /// Implement the `display` value adjustments from MathML Core.
    /// <https://w3c.github.io/mathml-core/#new-display-math-value>
    fn adjust_for_mathml_display<E>(&mut self, element: Option<E>)
    where
        E: TElement,
    {
        let display = *self.style.get_box().get_display();
        if display.inside() != DisplayInside::Math {
            return;
        }

        if element.is_some_and(|element| self.style.pseudo.is_none() && element.is_mathml_element())
        {
            return;
        }

        self.style
            .mutate_box()
            .set_display(display.with_inside(DisplayInside::Flow));
    }

    /// Flag the style of a canvas whose children are drawable content, and
    /// blockify and statically position the children of such a canvas.
    /// <https://github.com/WICG/html-in-canvas>
    fn adjust_for_drawable_canvas<E>(
        &mut self,
        layout_parent_style: &ComputedValues,
        element: Option<E>,
    ) where
        E: TElement,
    {
        if self.style.pseudo.is_some() {
            return;
        }
        let Some(element) = element else {
            return;
        };
        if element.is_drawable_canvas() {
            self.style.add_flags(ComputedValueFlags::IS_DRAWABLE_CANVAS);
        }
        if element.is_drawable_element()
            && *self.style.get_box().get_isolation() != Isolation::Isolate
        {
            self.style.mutate_box().set_isolation(Isolation::Isolate);
        }
        if !layout_parent_style
            .flags
            .contains(ComputedValueFlags::IS_DRAWABLE_CANVAS)
        {
            return;
        }
        if *self.style.get_box().get_position() != Position::Static {
            self.style.mutate_box().set_position(Position::Static);
        }
        let display = *self.style.get_box().get_display();
        let blockified_display = display.equivalent_block_display(false);
        if display != blockified_display {
            self.style
                .mutate_box()
                .set_adjusted_display(blockified_display, false);
        }
    }

    /// Apply the blockification rules based on the table in CSS 2.2 section 9.7.
    /// <https://drafts.csswg.org/css2/visuren.html#dis-pos-flo>
    /// A ::marker pseudo-element with 'list-style-position:outside' needs to
    /// have its 'display' blockified, unless the ::marker is for an inline
    /// list-item (for which 'list-style-position:outside' behaves as 'inside').
    /// https://drafts.csswg.org/css-lists-3/#list-style-position-property
    fn blockify_if_necessary<E>(&mut self, layout_parent_style: &ComputedValues, element: Option<E>)
    where
        E: TElement,
    {
        let mut blockify = false;
        macro_rules! blockify_if {
            ($if_what:expr) => {
                if !blockify {
                    blockify = $if_what;
                }
            };
        }

        blockify_if!(self.style.is_root_element);
        if !self.skip_item_display_fixup(element) {
            let parent_display = *layout_parent_style.get_box().get_display();
            blockify_if!(parent_display.is_item_container());
        }

        let is_item_or_root = blockify;

        blockify_if!(self.style.is_floating());
        blockify_if!(self.style.is_absolutely_positioned());

        if !blockify {
            return;
        }

        let display = *self.style.get_box().get_display();
        let blockified_display = display.equivalent_block_display(self.style.is_root_element);
        if display != blockified_display {
            self.style
                .mutate_box()
                .set_adjusted_display(blockified_display, is_item_or_root);
        }
    }

    /// Compute a few common flags for both text and element's style.
    fn set_bits(&mut self) {
        let box_style = self.style.get_box();
        let display = *box_style.get_display();

        if !display.is_contents() {
            if !self.style.get_text().get_text_decoration_line().is_empty() {
                self.style
                    .add_flags(ComputedValueFlags::HAS_TEXT_DECORATION_LINES);
            }

            if *self.style.get_effects().get_opacity() == 0. {
                self.style
                    .add_flags(ComputedValueFlags::IS_IN_OPACITY_ZERO_SUBTREE);
            }
        } else if self
            .style
            .get_parent_box()
            .get_display()
            .is_item_container()
            || self
                .style
                .get_parent_flags()
                .contains(ComputedValueFlags::DISPLAY_CONTENTS_IN_ITEM_CONTAINER)
        {
            self.style
                .add_flags(ComputedValueFlags::DISPLAY_CONTENTS_IN_ITEM_CONTAINER);
        }

        if self.style.pseudo.is_some_and(|p| p.is_first_line()) {
            self.style
                .add_flags(ComputedValueFlags::IS_IN_FIRST_LINE_SUBTREE);
        }

        if self.style.is_root_element {
            self.style
                .add_flags(ComputedValueFlags::IS_ROOT_ELEMENT_STYLE);
        }

        #[cfg(feature = "gecko")]
        if box_style
            .get_effective_containment()
            .contains(Contain::STYLE)
        {
            self.style
                .add_flags(ComputedValueFlags::SELF_OR_ANCESTOR_HAS_CONTAIN_STYLE);
        }

        if box_style.get_container_type().is_size_container_type() {
            self.style
                .add_flags(ComputedValueFlags::SELF_OR_ANCESTOR_HAS_SIZE_CONTAINER_TYPE);
        }

        if box_style.get_container_type().intersects(
            crate::values::computed::ContainerType::SCROLL_STATE
                | crate::values::computed::ContainerType::ANCHORED,
        ) {
            self.style
                .add_flags(ComputedValueFlags::SELF_OR_ANCESTOR_HAS_SCROLL_STATE_CONTAINER_TYPE);
        }
    }

    /// Adjust the style for text style.
    ///
    /// The adjustments here are a subset of the adjustments generally, because
    /// text only inherits properties.
    ///
    /// Note that this, for Gecko, comes through Servo_ComputedValues_Inherit.
    #[cfg(feature = "gecko")]
    pub fn adjust_for_text(&mut self) {
        debug_assert!(!self.style.is_root_element);
        self.adjust_for_text_combine_upright();
        self.adjust_for_text_in_ruby();
        self.set_bits();
    }

    /// Change writing mode of the text frame for text-combine-upright.
    ///
    /// It is safe to look at our own style because we are looking at inherited
    /// properties, and text is just plain inheritance.
    ///
    /// TODO(emilio): we should (Gecko too) revise these adjustments in presence
    /// of display: contents.
    ///
    /// FIXME(emilio): How does this play with logical properties? Doesn't
    /// mutating writing-mode change the potential physical sides chosen?
    #[cfg(feature = "gecko")]
    fn adjust_for_text_combine_upright(&mut self) {
        use crate::computed_values::text_combine_upright::T as TextCombineUpright;
        use crate::computed_values::writing_mode::T as WritingMode;
        use crate::logical_geometry;

        let writing_mode = *self.style.get_inherited_box().get_writing_mode();
        let text_combine_upright = *self.style.get_inherited_text().get_text_combine_upright();

        if matches!(
            writing_mode,
            WritingMode::VerticalRl | WritingMode::VerticalLr
        ) && text_combine_upright == TextCombineUpright::All
        {
            self.style.add_flags(ComputedValueFlags::IS_TEXT_COMBINED);
            self.style
                .mutate_inherited_box()
                .set_writing_mode(WritingMode::HorizontalTb);
            self.style.writing_mode =
                logical_geometry::WritingMode::new(self.style.get_inherited_box());
        }
    }

    /// Unconditionally propagates the line break suppression flag to text, and
    /// additionally it applies it if it is in any ruby box.
    ///
    /// This is necessary because its parent may not itself have the flag set
    /// (e.g. ruby or ruby containers), thus we may not inherit the flag from
    /// them.
    #[cfg(feature = "gecko")]
    fn adjust_for_text_in_ruby(&mut self) {
        let parent_display = *self.style.get_parent_box().get_display();
        if parent_display.is_ruby_type()
            || self
                .style
                .get_parent_flags()
                .contains(ComputedValueFlags::SHOULD_SUPPRESS_LINEBREAK)
        {
            self.style
                .add_flags(ComputedValueFlags::SHOULD_SUPPRESS_LINEBREAK);
        }
    }

    /// <https://drafts.csswg.org/css-writing-modes-3/#block-flow:>
    ///
    ///    If a box has a different writing-mode value than its containing
    ///    block:
    ///
    ///        - If the box has a specified display of inline, its display
    ///          computes to inline-block. [CSS21]
    ///
    /// This matches the adjustment that Gecko does, not exactly following
    /// the spec. See also:
    ///
    /// <https://lists.w3.org/Archives/Public/www-style/2017Mar/0045.html>
    /// <https://github.com/servo/servo/issues/15754>
    fn adjust_for_writing_mode(&mut self, layout_parent_style: &ComputedValues) {
        let our_writing_mode = *self.style.get_inherited_box().get_writing_mode();
        let parent_writing_mode = *layout_parent_style.get_inherited_box().get_writing_mode();

        if our_writing_mode != parent_writing_mode
            && *self.style.get_box().get_display() == Display::Inline
        {
            // TODO(emilio): Figure out if we can just set the adjusted display
            // on Gecko too and unify this code path.
            if cfg!(feature = "servo") {
                self.style
                    .mutate_box()
                    .set_adjusted_display(Display::InlineBlock, false);
            } else {
                self.style.mutate_box().set_display(Display::InlineBlock);
            }
        }
    }

    /// CSS overflow-x and overflow-y require some fixup as well in some cases.
    /// https://drafts.csswg.org/css-overflow-3/#overflow-properties
    /// "Computed value: as specified, except with `visible`/`clip` computing to
    /// `auto`/`hidden` (respectively) if one of `overflow-x` or `overflow-y` is
    /// neither `visible` nor `clip`."
    /// `outline-color: auto` computes to currentcolor unless `outline-style`
    /// is `auto`.
    /// <https://drafts.csswg.org/css-ui-4/#outline-color>
    fn adjust_for_outline_color(&mut self) {
        use crate::values::computed::OutlineStyle;
        use crate::values::generics::color::{Color, ColorOrAuto};
        let outline = self.style.get_outline();
        if matches!(outline.get_outline_color(), ColorOrAuto::Auto)
            && *outline.get_outline_style() != OutlineStyle::Auto
        {
            self.style
                .mutate_outline()
                .set_outline_color(ColorOrAuto::Color(Color::currentcolor()));
        }
    }

    fn adjust_for_overflow(&mut self) {
        let overflow_x = *self.style.get_box().get_overflow_x();
        let overflow_y = *self.style.get_box().get_overflow_y();
        if overflow_x == overflow_y {
            return; // optimization for the common case
        }

        if overflow_x.is_scrollable() != overflow_y.is_scrollable() {
            let box_style = self.style.mutate_box();
            box_style.set_overflow_x(overflow_x.to_scrollable());
            box_style.set_overflow_y(overflow_y.to_scrollable());
        }
    }

    #[cfg(feature = "gecko")]
    fn adjust_for_contain(&mut self) {
        let box_style = self.style.get_box();
        let container_type = *box_style.get_container_type();
        let content_visibility = *box_style.get_content_visibility();
        if !container_type.is_size_container_type()
            && content_visibility == ContentVisibility::Visible
        {
            debug_assert_eq!(
                box_style.get_contain(),
                box_style.get_effective_containment()
            );
            return;
        }
        let old_contain = *box_style.get_contain();
        let mut new_contain = old_contain;
        match content_visibility {
            ContentVisibility::Visible => {},
            // `content-visibility:auto` also applies size containment when content
            // is not relevant (and therefore skipped). This is checked in
            // nsIFrame::GetContainSizeAxes.
            ContentVisibility::Auto => {
                new_contain.insert(Contain::LAYOUT | Contain::PAINT | Contain::STYLE)
            },
            ContentVisibility::Hidden => new_contain
                .insert(Contain::LAYOUT | Contain::PAINT | Contain::SIZE | Contain::STYLE),
        }
        if container_type.intersects(ContainerType::INLINE_SIZE) {
            // https://drafts.csswg.org/css-contain-3/#valdef-container-type-inline-size:
            //     Applies layout containment, style containment, and inline-size
            //     containment to the principal box.
            new_contain.insert(Contain::STYLE | Contain::INLINE_SIZE);
        } else if container_type.intersects(ContainerType::SIZE) {
            // https://drafts.csswg.org/css-contain-3/#valdef-container-type-size:
            //     Applies layout containment, style containment, and size
            //     containment to the principal box.
            new_contain.insert(Contain::STYLE | Contain::SIZE);
        }
        if new_contain == old_contain {
            debug_assert_eq!(
                box_style.get_contain(),
                box_style.get_effective_containment()
            );
            return;
        }
        self.style
            .mutate_box()
            .set_effective_containment(new_contain);
    }

    /// content-visibility: auto should force contain-intrinsic-size to gain
    /// an auto value
    ///
    /// <https://github.com/w3c/csswg-drafts/issues/8407>
    #[cfg(feature = "gecko")]
    fn adjust_for_contain_intrinsic_size(&mut self) {
        let content_visibility = *self.style.get_box().get_content_visibility();
        if content_visibility != ContentVisibility::Auto {
            return;
        }

        let pos = self.style.get_position();
        let new_width = pos.get_contain_intrinsic_width().add_auto_if_needed();
        let new_height = pos.get_contain_intrinsic_height().add_auto_if_needed();
        if new_width.is_none() && new_height.is_none() {
            return;
        }

        let pos = self.style.mutate_position();
        if let Some(width) = new_width {
            pos.set_contain_intrinsic_width(width);
        }
        if let Some(height) = new_height {
            pos.set_contain_intrinsic_height(height);
        }
    }

    /// Handles the relevant sections in:
    ///
    /// https://drafts.csswg.org/css-display/#unbox-html
    ///
    /// And forbidding display: contents in pseudo-elements, at least for now.
    fn adjust_for_prohibited_display_contents<E>(&mut self, element: Option<E>)
    where
        E: TElement,
    {
        if *self.style.get_box().get_display() != Display::Contents {
            return;
        }

        // FIXME(emilio): ::before and ::after should support display: contents, see bug 1418138.
        #[cfg(feature = "gecko")]
        if self.style.pseudo.is_some_and(|p| !p.is_element_backed()) {
            self.style.mutate_box().set_display(Display::Inline);
            return;
        }

        let element = match element {
            Some(e) => e,
            None => return,
        };

        if is_effective_display_none_for_display_contents(element) {
            self.style.mutate_box().set_display(Display::None);
        }
    }

    /// <textarea>'s editor root needs to inherit the overflow value from its
    /// parent, but we need to make sure it's still scrollable.
    #[cfg(feature = "gecko")]
    fn adjust_for_text_control_editing_root(&mut self) {
        use crate::properties::longhands::white_space_collapse::computed_value::T as WhiteSpaceCollapse;
        use crate::selector_parser::PseudoElement;

        if self.style.pseudo != Some(&PseudoElement::MozTextControlEditingRoot) {
            return;
        }

        let old_collapse = *self.style.get_inherited_text().get_white_space_collapse();
        let new_collapse = match old_collapse {
            WhiteSpaceCollapse::Preserve | WhiteSpaceCollapse::BreakSpaces => old_collapse,
            WhiteSpaceCollapse::Collapse
            | WhiteSpaceCollapse::PreserveSpaces
            | WhiteSpaceCollapse::PreserveBreaks => WhiteSpaceCollapse::Preserve,
        };
        if new_collapse != old_collapse {
            self.style
                .mutate_inherited_text()
                .set_white_space_collapse(new_collapse);
        }
    }

    /// If a <fieldset> has grid/flex display type, we need to inherit
    /// this type into its ::-moz-fieldset-content anonymous box.
    #[cfg(feature = "gecko")]
    fn adjust_for_fieldset_content(&mut self) {
        use crate::selector_parser::PseudoElement;
        if self.style.pseudo != Some(&PseudoElement::MozFieldsetContent) {
            return;
        }
        let parent_display = *self.style.get_parent_box().get_display();
        debug_assert!(
            !parent_display.is_contents(),
            "How did we create a fieldset-content box with display: contents?"
        );
        let new_display = match parent_display {
            Display::Flex | Display::InlineFlex => Some(Display::Flex),
            Display::Grid | Display::InlineGrid => Some(Display::Grid),
            _ => None,
        };
        if let Some(new_display) = new_display {
            self.style.mutate_box().set_display(new_display);
        }
    }

    /// -moz-center, -moz-left and -moz-right are used for HTML's alignment.
    ///
    /// This is covering the <div align="right"><table>...</table></div> case.
    ///
    /// In this case, we don't want to inherit the text alignment into the
    /// table.
    fn adjust_for_table_text_align(&mut self) {
        use crate::properties::longhands::text_align::computed_value::T as TextAlign;
        if *self.style.get_box().get_display() != Display::Table {
            return;
        }

        match *self.style.get_inherited_text().get_text_align() {
            TextAlign::MozLeft | TextAlign::MozCenter | TextAlign::MozRight => {},
            _ => return,
        }

        self.style
            .mutate_inherited_text()
            .set_text_align(TextAlign::Start)
    }

    #[cfg(feature = "gecko")]
    fn should_suppress_linebreak<E>(&self, element: Option<E>) -> bool
    where
        E: TElement,
    {
        let self_box = self.style.get_box();
        // Line break suppression should only be propagated to in-flow children.
        if !self_box.get_display().is_contents()
            && (self_box.get_float().is_floating()
                || self_box.get_position().is_absolutely_positioned())
        {
            return false;
        }
        let parent_display = *self.style.get_parent_box().get_display();
        if self
            .style
            .get_parent_flags()
            .contains(ComputedValueFlags::SHOULD_SUPPRESS_LINEBREAK)
        {
            // Line break suppression is propagated to any children of
            // line participants, and across display: contents boundaries.
            if parent_display.is_line_participant() || parent_display.is_contents() {
                return true;
            }
        }
        match *self_box.get_display() {
            // Ruby base and text are always non-breakable.
            Display::RubyBase | Display::RubyText => true,
            // Ruby base container and text container are breakable.
            // Non-HTML elements may not form ruby base / text container because
            // they may not respect ruby-internal display values, so we can't
            // make them escaped from line break suppression.
            // Note that, when certain HTML tags, e.g. form controls, have ruby
            // level container display type, they could also escape from the
            // line break suppression flag while they shouldn't. However, it is
            // generally fine as far as they can't break the line inside them.
            Display::RubyBaseContainer | Display::RubyTextContainer
                if element.is_none_or(|e| e.is_html_element()) =>
            {
                false
            },
            // Anything else is non-breakable if and only if its layout parent
            // has a ruby display type, because any of the ruby boxes can be
            // anonymous.
            _ => parent_display.is_ruby_type(),
        }
    }

    /// Do ruby-related style adjustments, which include:
    /// * propagate the line break suppression flag,
    /// * inlinify block descendants,
    /// * suppress border and padding for ruby level containers,
    /// * correct unicode-bidi.
    #[cfg(feature = "gecko")]
    fn adjust_for_ruby<E>(&mut self, element: Option<E>)
    where
        E: TElement,
    {
        use crate::properties::longhands::unicode_bidi::computed_value::T as UnicodeBidi;

        let self_display = *self.style.get_box().get_display();
        // Check whether line break should be suppressed for this element.
        if self.should_suppress_linebreak(element) {
            self.style
                .add_flags(ComputedValueFlags::SHOULD_SUPPRESS_LINEBREAK);
            // Inlinify the display type if allowed.
            if !self.skip_item_display_fixup(element) {
                let inline_display = self_display.inlinify();
                if self_display != inline_display {
                    self.style
                        .mutate_box()
                        .set_adjusted_display(inline_display, false);
                }
            }
        }
        // Suppress border and padding for ruby level containers.
        // This is actually not part of the spec. It is currently unspecified
        // how border and padding should be handled for ruby level container,
        // and suppressing them here make it easier for layout to handle.
        if self_display.is_ruby_level_container() {
            self.style.reset_border_struct();
            self.style.reset_padding_struct();
        }

        // Force bidi isolation on all internal ruby boxes and ruby container
        // per spec https://drafts.csswg.org/css-ruby-1/#bidi
        if self_display.is_ruby_type() {
            let new_value = match *self.style.get_text().get_unicode_bidi() {
                UnicodeBidi::Normal | UnicodeBidi::Embed => Some(UnicodeBidi::Isolate),
                UnicodeBidi::BidiOverride => Some(UnicodeBidi::IsolateOverride),
                _ => None,
            };
            if let Some(new_value) = new_value {
                self.style.mutate_text().set_unicode_bidi(new_value);
            }
        }
    }

    fn enforce_link_underline(&mut self) {
        use crate::values::computed::{Color, TextDecorationLine, TextDecorationStyle};

        let text_style = self.style.get_text();
        let old_line = *text_style.get_text_decoration_line();
        let needs_adjustment = !old_line.intersects(TextDecorationLine::UNDERLINE)
            || text_style.get_text_decoration_style() != &TextDecorationStyle::Solid
            || text_style.get_text_decoration_color() != &Color::CurrentColor;
        if !needs_adjustment {
            return;
        }

        let text_style = self.style.mutate_text();
        // Preserve any existing flags that could be mixed with underline.
        let new_line = (old_line & TextDecorationLine::MIXED_FLAGS) | TextDecorationLine::UNDERLINE;
        text_style.set_text_decoration_line(new_line);
        text_style.set_text_decoration_color(Color::CurrentColor);
        text_style.set_text_decoration_style(TextDecorationStyle::Solid);
    }

    /// Sets or unset the RELEVANT_LINK_VISITED flag if we're a link (note that it's otherwise
    /// propagated via flag inheritance), and enforces underlines if configured to do so.
    fn adjust_for_links<E>(&mut self, element: Option<E>)
    where
        E: TElement,
    {
        if !self.style.has_visited_style() {
            // Not inside a link.
            return;
        }

        let is_link_element = self.style.pseudo.is_none() && element.is_some_and(|e| e.is_link());
        if !is_link_element {
            return;
        }

        if crate::pref!("layout.css.always_underline_links") {
            self.enforce_link_underline();
        }

        if element.unwrap().is_visited_link() {
            self.style
                .add_flags(ComputedValueFlags::IS_RELEVANT_LINK_VISITED);
        } else {
            // Need to remove to handle unvisited link inside visited.
            self.style
                .remove_flags(ComputedValueFlags::IS_RELEVANT_LINK_VISITED);
        }
    }

    /// Resolves "justify-items: legacy" based on the inherited style if needed
    /// to comply with:
    ///
    /// <https://drafts.csswg.org/css-align/#valdef-justify-items-legacy>
    fn adjust_for_justify_items(&mut self) {
        use crate::values::specified::align;
        let justify_items = *self.style.get_position().get_justify_items();
        if justify_items.specified != align::JustifyItems::legacy() {
            return;
        }

        let parent_justify_items = *self.style.get_parent_position().get_justify_items();

        if !parent_justify_items.computed.contains(AlignFlags::LEGACY) {
            return;
        }

        if parent_justify_items.computed == justify_items.computed {
            return;
        }

        self.style
            .mutate_position()
            .set_computed_justify_items(parent_justify_items.computed);
    }

    /// If '-webkit-appearance' is 'menulist' on a <select> element then
    /// the computed value of 'line-height' is 'normal'.
    ///
    /// https://github.com/w3c/csswg-drafts/issues/3257
    fn adjust_for_appearance<E>(&mut self, element: Option<E>)
    where
        E: TElement,
    {
        use crate::properties::longhands::appearance::computed_value::T as Appearance;
        use crate::properties::longhands::line_height::computed_value::T as LineHeight;

        let box_ = self.style.get_box();
        let appearance = match *box_.get_appearance() {
            Appearance::Auto => *box_.get__moz_default_appearance(),
            a => a,
        };

        if appearance == Appearance::Menulist {
            if *self.style.get_font().get_line_height() == LineHeight::normal() {
                return;
            }
            if self.style.pseudo.is_some() {
                return;
            }
            let is_html_select_element =
                element.is_some_and(|e| e.is_html_element() && e.local_name() == &*atom!("select"));
            if !is_html_select_element {
                return;
            }
            self.style
                .mutate_font()
                .set_line_height(LineHeight::normal());
        }
    }

    /// A legacy ::marker (i.e. no 'content') without an author-specified 'font-family'
    /// and 'list-style-type:disc|circle|square|disclosure-closed|disclosure-open'
    /// is assigned 'font-family:-moz-bullet-font'. (This is for <ul><li> etc.)
    /// We don't want synthesized italic/bold for this font, so turn that off too.
    /// Likewise for 'letter/word-spacing' -- unless the author specified it then reset
    /// them to their initial value because traditionally we never added such spacing
    /// between a legacy bullet and the list item's content, so we keep that behavior
    /// for web-compat reasons.
    /// We intentionally don't check 'list-style-image' below since we want it to use
    /// the same font as its fallback ('list-style-type') in case it fails to load.
    #[cfg(feature = "gecko")]
    fn adjust_for_marker_pseudo(&mut self, author_or_user_specified_properties: &LonghandIdSet) {
        use crate::values::computed::counters::Content;
        use crate::values::computed::font::{FontFamily, FontSynthesis, FontSynthesisStyle};
        use crate::values::computed::text::{LetterSpacing, WordSpacing};

        let is_legacy_marker = self.style.pseudo.is_some_and(|p| p.is_marker())
            && self.style.get_list().get_list_style_type().is_bullet()
            && matches!(self.style.get_counters().get_content(), Content::Normal);
        if !is_legacy_marker {
            return;
        }
        if !author_or_user_specified_properties.contains(LonghandId::FontFamily) {
            self.style
                .mutate_font()
                .set_font_family(FontFamily::moz_bullet().clone());

            // FIXME(mats): We can remove this if support for font-synthesis is added to @font-face rules.
            // Then we can add it to the @font-face rule in html.css instead.
            // https://github.com/w3c/csswg-drafts/issues/6081
            if !author_or_user_specified_properties.contains(LonghandId::FontSynthesisWeight) {
                self.style
                    .mutate_font()
                    .set_font_synthesis_weight(FontSynthesis::None);
            }
            if !author_or_user_specified_properties.contains(LonghandId::FontSynthesisStyle) {
                self.style
                    .mutate_font()
                    .set_font_synthesis_style(FontSynthesisStyle::None);
            }
        }
        if !author_or_user_specified_properties.contains(LonghandId::LetterSpacing) {
            self.style
                .mutate_inherited_text()
                .set_letter_spacing(LetterSpacing::normal());
        }
        if !author_or_user_specified_properties.contains(LonghandId::WordSpacing) {
            self.style
                .mutate_inherited_text()
                .set_word_spacing(WordSpacing::normal());
        }
    }

    /// Performs adjustments for position-try-fallbacks. The properties that need adjustments here
    /// are luckily not affected by previous adjustments nor by other computed-value-time effects,
    /// so we can just perform them here.
    ///
    /// NOTE(emilio): If we ever perform the interleaving dance, this could / should probably move
    /// around to the specific properties' to_computed_value implementations, but that seems
    /// overkill for now.
    fn adjust_for_try_tactic(&mut self, tactic: &PositionTryFallbacksTryTactic) {
        debug_assert!(!tactic.is_empty());
        // TODO: This is supposed to use the containing block's WM (bug 1995256).
        let wm = self.style.writing_mode;
        // TODO: Flip inset / margin / sizes percentages and anchor lookup sides as necessary.
        for tactic in tactic.iter() {
            use PositionTryFallbacksTryTacticKeyword::*;
            match tactic {
                FlipBlock => {
                    self.flip_self_alignment(/* block = */ true);
                    self.flip_insets_and_margins(/* horizontal = */ wm.is_vertical());
                },
                FlipInline => {
                    self.flip_self_alignment(/* block = */ false);
                    self.flip_insets_and_margins(/* horizontal = */ wm.is_horizontal());
                },
                FlipX => {
                    self.flip_self_alignment(/* block = */ wm.is_vertical());
                    self.flip_insets_and_margins(/* horizontal = */ true);
                },
                FlipY => {
                    self.flip_self_alignment(/* block = */ wm.is_horizontal());
                    self.flip_insets_and_margins(/* horizontal = */ false);
                },
                FlipStart => {
                    self.flip_start();
                },
            }
            self.apply_position_area_tactic(*tactic);
        }
    }

    fn apply_position_area_tactic(&mut self, tactic: PositionTryFallbacksTryTacticKeyword) {
        let pos = self.style.get_position();
        let old = *pos.get_position_area();
        let wm = self.style.writing_mode;
        let new = old.with_tactic(wm, tactic);
        if new == old {
            return;
        }
        let pos = self.style.mutate_position();
        pos.set_position_area(new);
    }

    // TODO: Could avoid some clones here and below.
    fn swap_insets(&mut self, a_side: PhysicalSide, b_side: PhysicalSide) {
        debug_assert_ne!(a_side, b_side);
        let pos = self.style.mutate_position();
        let mut a = pos.get_inset(a_side).clone();
        a.try_tactic_adjustment(a_side, b_side);
        let mut b = pos.get_inset(b_side).clone();
        b.try_tactic_adjustment(b_side, a_side);
        pos.set_inset(a_side, b);
        pos.set_inset(b_side, a);
    }

    fn swap_margins(&mut self, a_side: PhysicalSide, b_side: PhysicalSide) {
        debug_assert_ne!(a_side, b_side);
        let margin = self.style.get_margin();
        let mut a = margin.get_margin(a_side).clone();
        a.try_tactic_adjustment(a_side, b_side);
        let mut b = margin.get_margin(b_side).clone();
        b.try_tactic_adjustment(b_side, a_side);
        let margin = self.style.mutate_margin();
        margin.set_margin(a_side, b);
        margin.set_margin(b_side, a);
    }

    fn swap_sizes(&mut self, block_start: PhysicalSide, inline_start: PhysicalSide) {
        let pos = self.style.mutate_position();
        let mut min_width = pos.slow_clone_min_width();
        min_width.try_tactic_adjustment(inline_start, block_start);
        let mut max_width = pos.slow_clone_max_width();
        max_width.try_tactic_adjustment(inline_start, block_start);
        let mut width = pos.slow_clone_width();
        width.try_tactic_adjustment(inline_start, block_start);

        let mut min_height = pos.slow_clone_min_height();
        min_height.try_tactic_adjustment(block_start, inline_start);
        let mut max_height = pos.slow_clone_max_height();
        max_height.try_tactic_adjustment(block_start, inline_start);
        let mut height = pos.slow_clone_height();
        height.try_tactic_adjustment(block_start, inline_start);

        let pos = self.style.mutate_position();
        pos.set_width(height);
        pos.set_height(width);
        pos.set_max_width(max_height);
        pos.set_max_height(max_width);
        pos.set_min_width(min_height);
        pos.set_min_height(min_width);
    }

    fn flip_start(&mut self) {
        let wm = self.style.writing_mode;
        let bs = wm.block_start_physical_side();
        let is = wm.inline_start_physical_side();
        let be = wm.block_end_physical_side();
        let ie = wm.inline_end_physical_side();
        self.swap_sizes(bs, is);
        self.swap_insets(bs, is);
        self.swap_insets(ie, be);
        self.swap_margins(bs, is);
        self.swap_margins(ie, be);
        self.flip_alignment_start();
    }

    fn flip_insets_and_margins(&mut self, horizontal: bool) {
        if horizontal {
            self.swap_insets(PhysicalSide::Left, PhysicalSide::Right);
            self.swap_margins(PhysicalSide::Left, PhysicalSide::Right);
        } else {
            self.swap_insets(PhysicalSide::Top, PhysicalSide::Bottom);
            self.swap_margins(PhysicalSide::Top, PhysicalSide::Bottom);
        }
    }

    fn flip_alignment_start(&mut self) {
        let pos = self.style.get_position();
        let align = *pos.get_align_self();
        let mut justify = *pos.get_justify_self();
        if align == justify {
            return;
        }

        // Fix-up potential justify-self: {left, right} values which might end up as alignment
        // values.
        if matches!(justify.value(), AlignFlags::LEFT | AlignFlags::RIGHT) {
            let left = justify.value() == AlignFlags::LEFT;
            let ltr = self.style.writing_mode.is_bidi_ltr();
            justify = justify.with_value(if left == ltr {
                AlignFlags::SELF_START
            } else {
                AlignFlags::SELF_END
            });
        }

        let pos = self.style.mutate_position();
        pos.set_align_self(justify);
        pos.set_justify_self(align);
    }

    fn flip_self_alignment(&mut self, block: bool) {
        let pos = self.style.get_position();
        let cur = if block {
            *pos.get_align_self()
        } else {
            *pos.get_justify_self()
        };
        let flipped = cur.flip_position();
        if flipped == cur {
            return;
        }
        let pos = self.style.mutate_position();
        if block {
            pos.set_align_self(flipped);
        } else {
            pos.set_justify_self(flipped);
        }
    }

    /// Capability elements such as <geolocation> ignore the properties that could disguise them
    /// and keep others within bounds.
    ///
    /// https://wicg.github.io/PEPC/permission-element.html#styling
    #[cfg(feature = "servo")]
    fn adjust_for_capability_element<E>(&mut self, element: Option<E>)
    where
        E: TElement,
    {
        use crate::properties::longhands::cursor::computed_value::T as Cursor;
        use crate::values::computed::font::{FontStyle, FontWeight};
        use crate::values::computed::length::{MaxSize, Size};
        use crate::values::computed::text::GenericLetterSpacing;
        use crate::values::computed::{Length, LengthPercentage};
        use crate::values::generics::NonNegative;
        use crate::values::specified::ui::CursorKind;
        use app_units::Au;

        if self.style.pseudo.is_some() || !element.is_some_and(|e| e.is_capability_element()) {
            return;
        }
        let font = self.style.get_font();
        let em = font.font_size.computed_size().px();
        let weight = font.font_weight;
        let style = font.font_style;
        let clamp = |value: &LengthPercentage, min: f32, max: f32| {
            value.to_length().map(|length| {
                LengthPercentage::new_length(Length::new(length.px().clamp(min, max)))
            })
        };
        let length = |px: f32| NonNegative(LengthPercentage::new_length(Length::new(px.max(0.))));

        if self.style.get_outline().outline_offset < Au(0) {
            self.style.mutate_outline().set_outline_offset(Au(0));
        }
        if weight.value() < 200. {
            self.style
                .mutate_font()
                .set_font_weight(FontWeight::from_float(200.));
        }
        if style != FontStyle::NORMAL && style != FontStyle::ITALIC {
            self.style.mutate_font().set_font_style(FontStyle::NORMAL);
        }

        let text = self.style.get_inherited_text();
        let word_spacing = clamp(&text.word_spacing, 0., em * 0.5);
        let letter_spacing = clamp(&text.letter_spacing.0, em * -0.05, em * 0.2);
        if let Some(value) = word_spacing {
            self.style.mutate_inherited_text().set_word_spacing(value);
        }
        if let Some(value) = letter_spacing {
            self.style
                .mutate_inherited_text()
                .set_letter_spacing(GenericLetterSpacing(value));
        }

        let initial = self.style.device.default_computed_values();
        if self
            .style
            .get_effects()
            .box_shadow
            .0
            .iter()
            .any(|shadow| shadow.inset)
        {
            self.style
                .mutate_effects()
                .reset_box_shadow(initial.get_effects());
        }

        let position = self.style.get_position();
        let width_auto = position.width.is_auto();
        let height_auto = position.height.is_auto();
        let min_height = match position.min_height {
            Size::LengthPercentage(NonNegative(ref value)) => value.to_length().map(|l| l.px()),
            _ => Some(0.),
        };
        let max_height = match position.max_height {
            MaxSize::LengthPercentage(NonNegative(ref value)) => value.to_length().map(|l| l.px()),
            _ => Some(f32::INFINITY),
        };
        if let Some(px) = min_height {
            self.style
                .mutate_position()
                .set_min_height(Size::LengthPercentage(length(px.max(em).min(em * 3.))));
        }
        if let Some(px) = max_height {
            self.style
                .mutate_position()
                .set_max_height(MaxSize::LengthPercentage(length(px.min(em * 3.))));
        }
        self.style.mutate_position().set_min_width(Size::FitContent);

        let padding = self.style.get_padding();
        let horizontal = if width_auto {
            padding
                .padding_left
                .0
                .to_length()
                .map(|l| length(l.px().min(em * 5.)))
        } else {
            Some(length(0.))
        };
        let vertical = if height_auto {
            padding
                .padding_top
                .0
                .to_length()
                .map(|l| length(l.px().min(em)))
        } else {
            Some(length(0.))
        };
        if let Some(value) = horizontal {
            self.style.mutate_padding().set_padding_left(value.clone());
            self.style.mutate_padding().set_padding_right(value);
        }
        if let Some(value) = vertical {
            self.style.mutate_padding().set_padding_top(value.clone());
            self.style.mutate_padding().set_padding_bottom(value);
        }

        let background = self.style.mutate_background();
        background.reset_background_image(initial.get_background());
        let border = self.style.mutate_border();
        border.reset_border_image_source(initial.get_border());
        border.reset_corner_top_left_shape(initial.get_border());
        border.reset_corner_top_right_shape(initial.get_border());
        border.reset_corner_bottom_left_shape(initial.get_border());
        border.reset_corner_bottom_right_shape(initial.get_border());
        let svg = self.style.mutate_svg();
        svg.reset_clip_path(initial.get_svg());
        svg.reset_mask_image(initial.get_svg());
        let effects = self.style.mutate_effects();
        effects.reset_filter(initial.get_effects());
        let box_ = self.style.mutate_box();
        box_.reset_transform(initial.get_box());
        box_.reset_content_visibility(initial.get_box());
        box_.reset_contain(initial.get_box());
        box_.reset_container_type(initial.get_box());
        box_.reset_container_name(initial.get_box());
        let position = self.style.mutate_position();
        position.reset_contain_intrinsic_width(initial.get_position());
        position.reset_contain_intrinsic_height(initial.get_position());
        self.style.mutate_inherited_ui().set_cursor(Cursor {
            images: Default::default(),
            keyword: CursorKind::Pointer,
        });
    }

    /// Adjusts the style to account for various fixups that don't fit naturally into the cascade.
    #[allow(unused_variables)]
    pub fn adjust<E>(
        &mut self,
        layout_parent_style: &ComputedValues,
        element: Option<E>,
        try_tactic: &PositionTryFallbacksTryTactic,
        author_or_user_specified_properties: &LonghandIdSet,
    ) where
        E: TElement,
    {
        if cfg!(debug_assertions)
            && let Some(e) = element
            && let Some(p) = e.implemented_pseudo_element()
        {
            // It'd be nice to assert `self.style.pseudo == Some(&pseudo)`,
            // but we do resolve ::-moz-list pseudos on ::before / ::after
            // content, sigh.
            debug_assert!(
                self.style.pseudo.is_some(),
                "Someone really messed up (no pseudo style for {e:?}, {p:?})"
            );
        }
        // FIXME(emilio): The apply_declarations callsite in Servo's
        // animation, and the font stuff for Gecko
        // (Stylist::compute_for_declarations) should pass an element to
        // cascade(), then we can make this assertion hold everywhere.
        // debug_assert!(
        //     element.is_some() || self.style.pseudo.is_some(),
        //     "Should always have an element around for non-pseudo styles"
        // );

        self.adjust_for_links(element);
        self.adjust_for_prohibited_display_contents(element);
        #[cfg(feature = "gecko")]
        {
            self.adjust_for_fieldset_content();
            self.adjust_for_text_control_editing_root();
        }
        self.adjust_for_top_layer();
        self.adjust_for_drawable_canvas(layout_parent_style, element);
        self.blockify_if_necessary(layout_parent_style, element);
        self.adjust_for_webkit_line_clamp();
        self.adjust_for_position();
        self.adjust_for_outline_color();
        self.adjust_for_overflow();
        #[cfg(feature = "gecko")]
        {
            self.adjust_for_contain();
            self.adjust_for_contain_intrinsic_size();
        }
        self.adjust_for_justify_items();
        self.adjust_for_table_text_align();
        self.adjust_for_writing_mode(layout_parent_style);
        #[cfg(feature = "gecko")]
        self.adjust_for_ruby(element);
        self.adjust_for_mathml_display(element);
        self.adjust_for_appearance(element);
        #[cfg(feature = "servo")]
        self.adjust_for_capability_element(element);
        #[cfg(feature = "gecko")]
        self.adjust_for_marker_pseudo(author_or_user_specified_properties);
        if !try_tactic.is_empty() {
            self.adjust_for_try_tactic(try_tactic);
        }
        #[cfg(feature = "servo")]
        self.adjust_for_anchor_functions();
        self.set_bits();
    }
}

#[cfg(feature = "servo")]
use crate::logical_geometry::PhysicalAxis;
#[cfg(feature = "servo")]
use crate::values::DashedIdent;
#[cfg(feature = "servo")]
use crate::values::computed::length_percentage::{
    AllowAnchorPosResolutionInCalcPercentage, AnchorResolver, Unpacked,
};
#[cfg(feature = "servo")]
use crate::values::computed::position::{AnchorSide, Inset};
#[cfg(feature = "servo")]
use crate::values::computed::{Length, LengthPercentage, Margin, MaxSize, Size};
#[cfg(feature = "servo")]
use crate::values::generics::NonNegative;
#[cfg(feature = "servo")]
use crate::values::generics::length::AnchorSizeKeyword;
#[cfg(feature = "servo")]
use crate::values::generics::position::TreeScoped;

#[cfg(feature = "servo")]
const SIDES: [PhysicalSide; 4] = [
    PhysicalSide::Top,
    PhysicalSide::Right,
    PhysicalSide::Bottom,
    PhysicalSide::Left,
];

#[cfg(feature = "servo")]
fn side_axis(side: PhysicalSide) -> PhysicalAxis {
    match side {
        PhysicalSide::Top | PhysicalSide::Bottom => PhysicalAxis::Vertical,
        PhysicalSide::Left | PhysicalSide::Right => PhysicalAxis::Horizontal,
    }
}

#[cfg(feature = "servo")]
fn is_anchor_size(value: &Size) -> bool {
    matches!(
        value,
        Size::AnchorSizeFunction(_) | Size::AnchorContainingCalcFunction(_)
    )
}

#[cfg(feature = "servo")]
fn is_anchor_max_size(value: &MaxSize) -> bool {
    matches!(
        value,
        MaxSize::AnchorSizeFunction(_) | MaxSize::AnchorContainingCalcFunction(_)
    )
}

/// Whether the inset, margin or sizing properties of `style` use `anchor()` or `anchor-size()`.
#[cfg(feature = "servo")]
pub fn has_anchor_functions(
    position: &crate::properties::style_structs::Position,
    margin: &crate::properties::style_structs::Margin,
) -> bool {
    SIDES.iter().any(|&side| {
        !matches!(
            position.get_inset(side),
            Inset::Auto | Inset::LengthPercentage(_)
        ) || !matches!(
            margin.get_margin(side),
            Margin::Auto | Margin::LengthPercentage(_)
        )
    }) || is_anchor_size(&position.width)
        || is_anchor_size(&position.height)
        || is_anchor_size(&position.min_width)
        || is_anchor_size(&position.min_height)
        || is_anchor_max_size(&position.max_width)
        || is_anchor_max_size(&position.max_height)
}

#[cfg(feature = "servo")]
fn resolve_calc(
    value: &LengthPercentage,
    allowed: AllowAnchorPosResolutionInCalcPercentage,
    resolver: &mut dyn AnchorResolver,
) -> Option<LengthPercentage> {
    match value.unpack() {
        Unpacked::Calc(calc) => calc.resolve_anchor_with(allowed, resolver).ok(),
        _ => Some(value.clone()),
    }
}

#[cfg(feature = "servo")]
fn resolve_inset(
    value: &Inset,
    side: PhysicalSide,
    resolver: &mut dyn AnchorResolver,
) -> Option<Inset> {
    let (resolved, fallback) = match value {
        Inset::Auto | Inset::LengthPercentage(_) => return Some(value.clone()),
        Inset::AnchorContainingCalcFunction(value) => {
            return resolve_calc(
                value,
                AllowAnchorPosResolutionInCalcPercentage::Both(side),
                resolver,
            )
            .map(Inset::LengthPercentage);
        },
        Inset::AnchorFunction(function) => (
            function
                .side
                .valid_for(side)
                .then(|| resolver.anchor(&function.target_element, &function.side, side))
                .flatten(),
            function.fallback.as_ref(),
        ),
        Inset::AnchorSizeFunction(function) => (
            resolver.anchor_size(&function.target_element, function.size, side_axis(side)),
            function.fallback.as_ref(),
        ),
    };
    match resolved {
        Some(length) => Some(Inset::LengthPercentage(LengthPercentage::new_length(
            length,
        ))),
        None => resolve_inset(fallback?, side, resolver),
    }
}

#[cfg(feature = "servo")]
fn resolve_margin(
    value: &Margin,
    axis: PhysicalAxis,
    resolver: &mut dyn AnchorResolver,
) -> Option<Margin> {
    match value {
        Margin::Auto | Margin::LengthPercentage(_) => Some(value.clone()),
        Margin::AnchorContainingCalcFunction(value) => resolve_calc(
            value,
            AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(axis),
            resolver,
        )
        .map(Margin::LengthPercentage),
        Margin::AnchorSizeFunction(function) => {
            match resolver.anchor_size(&function.target_element, function.size, axis) {
                Some(length) => Some(Margin::LengthPercentage(LengthPercentage::new_length(
                    length,
                ))),
                None => resolve_margin(function.fallback.as_ref()?, axis, resolver),
            }
        },
    }
}

#[cfg(feature = "servo")]
fn non_negative(length: Length) -> NonNegative<LengthPercentage> {
    NonNegative(LengthPercentage::new_length(Length::new(
        length.px().max(0.),
    )))
}

#[cfg(feature = "servo")]
fn resolve_size(
    value: &Size,
    axis: PhysicalAxis,
    resolver: &mut dyn AnchorResolver,
) -> Option<Size> {
    match value {
        Size::AnchorContainingCalcFunction(value) => resolve_calc(
            &value.0,
            AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(axis),
            resolver,
        )
        .map(|value| Size::LengthPercentage(NonNegative(value))),
        Size::AnchorSizeFunction(function) => {
            match resolver.anchor_size(&function.target_element, function.size, axis) {
                Some(length) => Some(Size::LengthPercentage(non_negative(length))),
                None => resolve_size(function.fallback.as_ref()?, axis, resolver),
            }
        },
        _ => Some(value.clone()),
    }
}

#[cfg(feature = "servo")]
fn resolve_max_size(
    value: &MaxSize,
    axis: PhysicalAxis,
    resolver: &mut dyn AnchorResolver,
) -> Option<MaxSize> {
    match value {
        MaxSize::AnchorContainingCalcFunction(value) => resolve_calc(
            &value.0,
            AllowAnchorPosResolutionInCalcPercentage::AnchorSizeOnly(axis),
            resolver,
        )
        .map(|value| MaxSize::LengthPercentage(NonNegative(value))),
        MaxSize::AnchorSizeFunction(function) => {
            match resolver.anchor_size(&function.target_element, function.size, axis) {
                Some(length) => Some(MaxSize::LengthPercentage(non_negative(length))),
                None => resolve_max_size(function.fallback.as_ref()?, axis, resolver),
            }
        },
        _ => Some(value.clone()),
    }
}

/// Replaces the `anchor()` and `anchor-size()` functions in the inset, margin and sizing
/// properties of `style` with the lengths `resolver` gives. A function that does not resolve uses
/// its fallback, and without one its property behaves as `unset`.
/// <https://drafts.csswg.org/css-anchor-position-1/#anchor-valid>
#[cfg(feature = "servo")]
pub fn resolve_anchor_functions(style: &mut StyleBuilder, resolver: &mut dyn AnchorResolver) {
    for side in SIDES {
        let inset = style.get_position().get_inset(side);
        if !matches!(inset, Inset::Auto | Inset::LengthPercentage(_)) {
            let inset = inset.clone();
            let resolved = resolve_inset(&inset, side, resolver).unwrap_or(Inset::Auto);
            style.mutate_position().set_inset(side, resolved);
        }
        let margin = style.get_margin().get_margin(side);
        if !matches!(margin, Margin::Auto | Margin::LengthPercentage(_)) {
            let margin = margin.clone();
            let resolved = resolve_margin(&margin, side_axis(side), resolver).unwrap_or(
                Margin::LengthPercentage(LengthPercentage::new_length(Length::new(0.))),
            );
            style.mutate_margin().set_margin(side, resolved);
        }
    }
    let position = style.get_position();
    let sizes = [
        (position.width.clone(), PhysicalAxis::Horizontal),
        (position.height.clone(), PhysicalAxis::Vertical),
        (position.min_width.clone(), PhysicalAxis::Horizontal),
        (position.min_height.clone(), PhysicalAxis::Vertical),
    ]
    .map(|(value, axis)| {
        is_anchor_size(&value).then(|| resolve_size(&value, axis, resolver).unwrap_or(Size::Auto))
    });
    let position = style.get_position();
    let max_sizes = [
        (position.max_width.clone(), PhysicalAxis::Horizontal),
        (position.max_height.clone(), PhysicalAxis::Vertical),
    ]
    .map(|(value, axis)| {
        is_anchor_max_size(&value)
            .then(|| resolve_max_size(&value, axis, resolver).unwrap_or(MaxSize::None))
    });
    let [width, height, min_width, min_height] = sizes;
    let [max_width, max_height] = max_sizes;
    if width.is_none()
        && height.is_none()
        && min_width.is_none()
        && min_height.is_none()
        && max_width.is_none()
        && max_height.is_none()
    {
        return;
    }
    let position = style.mutate_position();
    if let Some(value) = width {
        position.set_width(value);
    }
    if let Some(value) = height {
        position.set_height(value);
    }
    if let Some(value) = min_width {
        position.set_min_width(value);
    }
    if let Some(value) = min_height {
        position.set_min_height(value);
    }
    if let Some(value) = max_width {
        position.set_max_width(value);
    }
    if let Some(value) = max_height {
        position.set_max_height(value);
    }
}
