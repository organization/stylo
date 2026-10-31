/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Container queries.
//! https://drafts.csswg.org/css-conditional-5/#typedef-container-query

use super::feature::FeatureFlagsInfo;
use super::style::StyleQuery;
use super::{FeatureFlags, FeatureType, QueryFeatureExpression};
use crate::derives::*;
use crate::dom::AttributeTracker;
use crate::queries::boolean_expression::{BooleanExpr, BooleanExprTest};
use crate::stylesheets::CustomMediaEvaluator;
use crate::stylesheets::container_rule::AttrReferenceSet;
use crate::values::computed;
use crate::{parser::Parse, parser::ParserContext};
use cssparser::{Parser, Token};
use selectors::kleene_value::KleeneValue;
use std::fmt;
use style_traits::{CssWriter, ParseError, ToCss};

/// A `<container-query>`, which is a combination of container query tests.
/// https://drafts.csswg.org/css-conditional-5/#typedef-container-query
pub type ContainerQuery = BooleanExpr<ContainerQueryTest>;

impl ContainerQuery {
    /// Collect the attribute references in this query condition, if any.
    pub fn collect_attribute_references(&self, references: &mut AttrReferenceSet) {
        if let Self::Test(ContainerQueryTest::Style(style)) = self {
            style.collect_attribute_references(references)
        }
    }
}

/// A test in a `<container-query>`. This is generally like `<query-in-parens>`, but
/// it excludes the nested `(<container-query>)` type and the `<general-enclosed>`
/// type which are handled as part of `BooleanExpr<ContainerQueryTest>`.
/// https://drafts.csswg.org/css-conditional-5/#typedef-query-in-parens
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToCss, ToShmem)]
pub enum ContainerQueryTest {
    /// A simple feature expression, implicitly parenthesized.
    Feature(QueryFeatureExpression),
    /// A style() query.
    #[css(function = "style")]
    Style(StyleQuery),
    /// A scroll-state() query.
    #[css(function = "scroll-state")]
    ScrollState(Box<ScrollStateQuery>),
    /// An anchored() query.
    #[css(function = "anchored")]
    Anchored(Box<AnchoredQuery>),
}

impl Parse for ContainerQueryTest {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        match *input.next()? {
            Token::ParenthesisBlock => Ok(Self::Feature(input.parse_nested_block(|input| {
                QueryFeatureExpression::parse_in_parenthesis_block(
                    context,
                    input,
                    FeatureType::Container,
                )
            })?)),
            Token::Function(ref name)
                if name.eq_ignore_ascii_case("style") && StyleQuery::enabled() =>
            {
                Ok(Self::Style(input.parse_nested_block(|input| {
                    StyleQuery::parse_top_level(context, input)
                })?))
            },
            Token::Function(ref name)
                if name.eq_ignore_ascii_case("scroll-state") && ScrollStateQuery::enabled() =>
            {
                Ok(Self::ScrollState(Box::new(input.parse_nested_block(
                    |input| ScrollStateQuery::parse(context, input),
                )?)))
            },
            Token::Function(ref name)
                if name.eq_ignore_ascii_case("anchored") && AnchoredQuery::enabled() =>
            {
                Ok(Self::Anchored(Box::new(input.parse_nested_block(
                    |input| AnchoredQuery::parse(context, input),
                )?)))
            },
            _ => Err(ParseError::unexpected_token()),
        }
    }
}

impl BooleanExprTest for ContainerQueryTest {
    fn evaluate(
        &self,
        context: &computed::Context,
        custom: &mut CustomMediaEvaluator,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        match self {
            Self::Feature(feature) => feature.matches(context),
            Self::Style(style) => style.matches(context, attribute_tracker),
            Self::ScrollState(query) => query.matches(context, custom, attribute_tracker),
            Self::Anchored(query) => query.matches(context, custom, attribute_tracker),
        }
    }
}

impl FeatureFlagsInfo for ContainerQueryTest {
    fn feature_flags(&self) -> FeatureFlags {
        match self {
            Self::Feature(feature) => feature.feature_flags(),
            Self::Style(style) => FeatureFlags::STYLE | style.feature_flags(),
            Self::ScrollState(..) => FeatureFlags::CONTAINER_REQUIRES_SCROLL_STATE,
            Self::Anchored(..) => FeatureFlags::CONTAINER_REQUIRES_ANCHORED,
        }
    }
}

/// The argument of a `scroll-state()` container query.
///
/// https://drafts.csswg.org/css-conditional-5/#typedef-scroll-state-query
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub enum ScrollStateQuery {
    /// A single feature that is not wrapped in parentheses.
    Feature(QueryFeatureExpression),
    /// A condition made of features in parentheses.
    Condition(BooleanExpr<ScrollStateFeature>),
}

impl ToCss for ScrollStateQuery {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: fmt::Write,
    {
        match *self {
            Self::Feature(ref f) => f.to_css_without_parens(dest),
            Self::Condition(ref c) => c.to_css(dest),
        }
    }
}

impl ScrollStateQuery {
    fn enabled() -> bool {
        crate::pref!("layout.css.scroll-state.enabled")
    }

    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        if let Ok(feature) = input.try_parse(|input| {
            QueryFeatureExpression::parse_in_parenthesis_block(
                context,
                input,
                FeatureType::ScrollState,
            )
        }) {
            return Ok(Self::Feature(feature));
        }
        Ok(Self::Condition(BooleanExpr::parse(context, input)?))
    }

    fn matches(
        &self,
        context: &computed::Context,
        custom: &mut CustomMediaEvaluator,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        match *self {
            Self::Feature(ref f) => f.matches(context),
            Self::Condition(ref c) => c.evaluate(context, custom, attribute_tracker),
        }
    }
}

/// A parenthesized scroll-state feature inside a `scroll-state()` query.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToCss, ToShmem)]
pub struct ScrollStateFeature(QueryFeatureExpression);

impl Parse for ScrollStateFeature {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        input.expect_parenthesis_block()?;
        Ok(Self(input.parse_nested_block(|input| {
            QueryFeatureExpression::parse_in_parenthesis_block(
                context,
                input,
                FeatureType::ScrollState,
            )
        })?))
    }
}

impl BooleanExprTest for ScrollStateFeature {
    fn evaluate(
        &self,
        context: &computed::Context,
        _: &mut CustomMediaEvaluator,
        _: &mut AttributeTracker,
    ) -> KleeneValue {
        self.0.matches(context)
    }
}

/// The argument of an `anchored()` container query.
///
/// https://drafts.csswg.org/css-anchor-position-2/#anchored-container-queries
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub enum AnchoredQuery {
    /// A single feature that is not wrapped in parentheses.
    Feature(QueryFeatureExpression),
    /// A condition made of features in parentheses.
    Condition(BooleanExpr<AnchoredFeature>),
}

impl ToCss for AnchoredQuery {
    fn to_css<W>(&self, dest: &mut CssWriter<W>) -> fmt::Result
    where
        W: fmt::Write,
    {
        match *self {
            Self::Feature(ref f) => f.to_css_without_parens(dest),
            Self::Condition(ref c) => c.to_css(dest),
        }
    }
}

impl AnchoredQuery {
    fn enabled() -> bool {
        crate::pref!("layout.css.anchor-positioning.enabled", gecko = true)
    }

    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        if let Ok(feature) = input.try_parse(|input| {
            QueryFeatureExpression::parse_in_parenthesis_block(
                context,
                input,
                FeatureType::Anchored,
            )
        }) {
            return Ok(Self::Feature(feature));
        }
        Ok(Self::Condition(BooleanExpr::parse(context, input)?))
    }

    fn matches(
        &self,
        context: &computed::Context,
        custom: &mut CustomMediaEvaluator,
        attribute_tracker: &mut AttributeTracker,
    ) -> KleeneValue {
        match *self {
            Self::Feature(ref f) => f.matches(context),
            Self::Condition(ref c) => c.evaluate(context, custom, attribute_tracker),
        }
    }
}

/// A parenthesized anchored feature inside an `anchored()` query.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToCss, ToShmem)]
pub struct AnchoredFeature(QueryFeatureExpression);

impl Parse for AnchoredFeature {
    fn parse(context: &ParserContext, input: &mut Parser) -> Result<Self, ParseError> {
        input.expect_parenthesis_block()?;
        Ok(Self(input.parse_nested_block(|input| {
            QueryFeatureExpression::parse_in_parenthesis_block(
                context,
                input,
                FeatureType::Anchored,
            )
        })?))
    }
}

impl BooleanExprTest for AnchoredFeature {
    fn evaluate(
        &self,
        context: &computed::Context,
        _: &mut CustomMediaEvaluator,
        _: &mut AttributeTracker,
    ) -> KleeneValue {
        self.0.matches(context)
    }
}
