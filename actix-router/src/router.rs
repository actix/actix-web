use crate::{IntoPatterns, Resource, ResourceDef};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct ResourceId(pub u16);

/// Resource router.
///
/// It matches a [routing resource](Resource) to an ordered list of _routes_. Each is defined by a
/// single [`ResourceDef`] and contains two types of custom data:
/// 1. The route _value_, of the generic type `T`.
/// 1. Some _context_ data, of the generic type `U`, which is only provided to the check function in
///    [`recognize_fn`](Self::recognize_fn). This parameter defaults to `()` and can be omitted if
///    not required.
pub struct Router<T, U = ()> {
    routes: Vec<(ResourceDef, T, U)>,
}

impl<T, U> Router<T, U> {
    /// Constructs new `RouterBuilder` with empty route list.
    pub fn build() -> RouterBuilder<T, U> {
        RouterBuilder { routes: Vec::new() }
    }

    /// Finds the value in the router that matches a given [routing resource](Resource).
    ///
    /// The match result, including the captured dynamic segments, in the `resource`.
    pub fn recognize<R>(&self, resource: &mut R) -> Option<(&T, ResourceId)>
    where
        R: Resource,
    {
        self.recognize_fn(resource, |_, _| true)
    }

    /// Same as [`recognize`](Self::recognize) but returns a mutable reference to the matched value.
    pub fn recognize_mut<R>(&mut self, resource: &mut R) -> Option<(&mut T, ResourceId)>
    where
        R: Resource,
    {
        self.recognize_mut_fn(resource, |_, _| true)
    }

    /// Finds the value in the router that matches a given [routing resource](Resource) and passes
    /// an additional predicate check using context data.
    ///
    /// The `check` closure is executed first for each candidate route, passing the resource and
    /// the route's context data. If the closure returns true and the resource path matches the
    /// route definition, dynamic match segments are stored into `resource` and a reference to
    /// the matched _value_ is returned.
    pub fn recognize_fn<R, F>(&self, resource: &mut R, mut check: F) -> Option<(&T, ResourceId)>
    where
        R: Resource,
        F: FnMut(&R, &U) -> bool,
    {
        for (rdef, val, ctx) in self.routes.iter() {
            if !check(resource, ctx) {
                continue;
            }

            if rdef.capture_match_info(resource) {
                return Some((val, ResourceId(rdef.id())));
            }
        }

        None
    }

    /// Same as [`recognize_fn`](Self::recognize_fn) but returns a mutable reference to the matched
    /// value.
    pub fn recognize_mut_fn<R, F>(
        &mut self,
        resource: &mut R,
        mut check: F,
    ) -> Option<(&mut T, ResourceId)>
    where
        R: Resource,
        F: FnMut(&R, &U) -> bool,
    {
        for (rdef, val, ctx) in self.routes.iter_mut() {
            if !check(resource, ctx) {
                continue;
            }

            if rdef.capture_match_info(resource) {
                return Some((val, ResourceId(rdef.id())));
            }
        }

        None
    }

    /// Iterates over routes whose [`ResourceDef`] matches `path`, in registration order.
    pub fn matching_routes<'a, 'p>(
        &'a self,
        path: &'p str,
    ) -> impl Iterator<Item = (&'a ResourceDef, &'a T, &'a U)> + use<'a, 'p, T, U> {
        self.routes
            .iter()
            .filter(move |(rdef, _, _)| rdef.is_match(path))
            .map(|(rdef, val, ctx)| (rdef, val, ctx))
    }
}

/// Builder for an ordered [routing](Router) list.
pub struct RouterBuilder<T, U = ()> {
    routes: Vec<(ResourceDef, T, U)>,
}

impl<T, U> RouterBuilder<T, U> {
    /// Adds a new route to the end of the routing list.
    ///
    /// Returns mutable references to elements of the new route.
    pub fn push(
        &mut self,
        rdef: ResourceDef,
        val: T,
        ctx: U,
    ) -> (&mut ResourceDef, &mut T, &mut U) {
        self.routes.push((rdef, val, ctx));
        #[allow(clippy::map_identity)] // map is used to distribute &mut-ness to tuple elements
        self.routes
            .last_mut()
            .map(|(rdef, val, ctx)| (rdef, val, ctx))
            .unwrap()
    }

    /// Finish configuration and create router instance.
    pub fn finish(self) -> Router<T, U> {
        Router {
            routes: self.routes,
        }
    }
}

/// Convenience methods provided when context data impls [`Default`]
impl<T, U> RouterBuilder<T, U>
where
    U: Default,
{
    /// Registers resource for specified path.
    pub fn path(&mut self, path: impl IntoPatterns, val: T) -> (&mut ResourceDef, &mut T, &mut U) {
        self.push(ResourceDef::new(path), val, U::default())
    }

    /// Registers resource for specified path prefix.
    pub fn prefix(
        &mut self,
        prefix: impl IntoPatterns,
        val: T,
    ) -> (&mut ResourceDef, &mut T, &mut U) {
        self.push(ResourceDef::prefix(prefix), val, U::default())
    }

    /// Registers resource for [`ResourceDef`].
    pub fn rdef(&mut self, rdef: ResourceDef, val: T) -> (&mut ResourceDef, &mut T, &mut U) {
        self.push(rdef, val, U::default())
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        path::Path,
        router::{ResourceId, Router},
        ResourceDef,
    };

    #[allow(clippy::cognitive_complexity)]
    #[allow(clippy::literal_string_with_formatting_args)]
    #[test]
    fn test_recognizer_1() {
        let mut router = Router::<usize>::build();
        router.path("/name", 10).0.set_id(0);
        router.path("/name/{val}", 11).0.set_id(1);
        router.path("/name/{val}/index.html", 12).0.set_id(2);
        router.path("/file/{file}.{ext}", 13).0.set_id(3);
        router.path("/v{val}/{val2}/index.html", 14).0.set_id(4);
        router.path("/v/{tail:.*}", 15).0.set_id(5);
        router.path("/test2/{test}.html", 16).0.set_id(6);
        router.path("/{test}/index.html", 17).0.set_id(7);
        let mut router = router.finish();

        let mut path = Path::new("/unknown");
        assert!(router.recognize_mut(&mut path).is_none());

        macro_rules! assert_route {
            ($input:literal => $handler:expr, $id:expr) => {{
                let mut path = Path::new($input);
                let (handler, id) = router.recognize_mut(&mut path).expect($input);

                assert_eq!(*handler, $handler);
                assert_eq!(id, $id);
                path
            }};
        }

        let path = assert_route!("/name" => 10, ResourceId(0));
        assert!(path.is_empty());

        let path = assert_route!("/name/value" => 11, ResourceId(1));
        assert_eq!(path.get("val"), Some("value"));
        assert_eq!(&path["val"], "value");

        let path = assert_route!("/name/value2/index.html" => 12, ResourceId(2));
        assert_eq!(path.get("val"), Some("value2"));

        let path = assert_route!("/file/file.gz" => 13, ResourceId(3));
        assert_eq!(path.get("file"), Some("file"));
        assert_eq!(path.get("ext"), Some("gz"));

        let path = assert_route!("/v2/ttt/index.html" => 14, ResourceId(4));
        assert_eq!(path.get("val"), Some("2"));
        assert_eq!(path.get("val2"), Some("ttt"));

        let path = assert_route!("/v/blah-blah/index.html" => 15, ResourceId(5));
        assert_eq!(path.get("tail"), Some("blah-blah/index.html"));

        let path = assert_route!("/test2/index.html" => 16, ResourceId(6));
        assert_eq!(path.get("test"), Some("index"));

        let path = assert_route!("/bbb/index.html" => 17, ResourceId(7));
        assert_eq!(path.get("test"), Some("bbb"));
    }

    #[test]
    fn test_recognizer_2() {
        let mut router = Router::<usize>::build();
        router.path("/index.json", 10);
        router.path("/{source}.json", 11);
        let mut router = router.finish();

        let mut path = Path::new("/index.json");
        let (h, _) = router.recognize_mut(&mut path).unwrap();
        assert_eq!(*h, 10);

        let mut path = Path::new("/test.json");
        let (h, _) = router.recognize_mut(&mut path).unwrap();
        assert_eq!(*h, 11);
    }

    #[test]
    fn test_recognizer_with_prefix() {
        let mut router = Router::<usize>::build();
        router.path("/name", 10).0.set_id(0);
        router.path("/name/{val}", 11).0.set_id(1);
        let mut router = router.finish();

        let mut path = Path::new("/name");
        path.skip_bytes(5);
        assert!(router.recognize_mut(&mut path).is_none());

        let mut path = Path::new("/test/name");
        path.skip_bytes(5);
        let (h, _) = router.recognize_mut(&mut path).unwrap();
        assert_eq!(*h, 10);

        let mut path = Path::new("/test/name/value");
        path.skip_bytes(5);
        let (h, id) = router.recognize_mut(&mut path).unwrap();
        assert_eq!(*h, 11);
        assert_eq!(id, ResourceId(1));
        assert_eq!(path.get("val").unwrap(), "value");
        assert_eq!(&path["val"], "value");

        // same patterns
        let mut router = Router::<usize>::build();
        router.path("/name", 10);
        router.path("/name/{val}", 11);
        let mut router = router.finish();

        // test skip beyond path length
        let mut path = Path::new("/name");
        path.skip_bytes(6);
        assert!(router.recognize_mut(&mut path).is_none());

        let mut path = Path::new("/test2/name");
        path.skip_bytes(6);
        let (h, _) = router.recognize_mut(&mut path).unwrap();
        assert_eq!(*h, 10);

        let mut path = Path::new("/test2/name-test");
        path.skip_bytes(6);
        assert!(router.recognize_mut(&mut path).is_none());

        let mut path = Path::new("/test2/name/ttt");
        path.skip_bytes(6);
        let (h, _) = router.recognize_mut(&mut path).unwrap();
        assert_eq!(*h, 11);
        assert_eq!(&path["val"], "ttt");
    }

    #[test]
    fn builder_methods_expose_mutable_registration_parts() {
        let mut builder = Router::<u8, bool>::build();
        let (resource, value, context) = builder.prefix("/prefix", 1);
        resource.set_id(7);
        *value = 2;
        *context = true;

        let (resource, value, context) = builder.rdef(ResourceDef::new("/exact"), 3);
        resource.set_id(8);
        *value = 4;
        assert!(!*context);

        let router = builder.finish();

        let mut path = Path::new("/prefix/child");
        let (value, id) = router.recognize(&mut path).unwrap();
        assert_eq!(*value, 2);
        assert_eq!(id, ResourceId(7));
        assert_eq!(path.unprocessed(), "/child");

        let mut path = Path::new("/exact");
        let (value, id) = router.recognize(&mut path).unwrap();
        assert_eq!(*value, 4);
        assert_eq!(id, ResourceId(8));
    }

    #[test]
    fn recognize_fn_filters_matches_using_context() {
        let mut builder = Router::<u8, bool>::build();
        *builder.prefix("/prefix", 2).2 = true;
        builder.path("/exact", 4);
        let router = builder.finish();

        let mut path = Path::new("/prefix/child");
        let (value, _) = router
            .recognize_fn(&mut path, |resource, allowed| {
                resource.as_str().starts_with("/prefix") && *allowed
            })
            .unwrap();
        assert_eq!(*value, 2);
        assert_eq!(path.unprocessed(), "/child");

        let mut path = Path::new("/exact");
        assert!(router
            .recognize_fn(&mut path, |_, allowed| *allowed)
            .is_none());
        assert_eq!(path.unprocessed(), "/exact");
    }

    #[test]
    fn recognize_fn_routes_by_context_guard() {
        // Simulates Method / Virtual Host dispatch on identical paths
        let mut builder = Router::<&'static str, &'static str>::build();
        *builder.path("/users/{id}", "get_handler").2 = "GET";
        *builder.path("/users/{id}", "post_handler").2 = "POST";
        let router = builder.finish();

        let mut path = Path::new("/users/42");
        let (val, _) = router
            .recognize_fn(&mut path, |_, method| *method == "POST")
            .unwrap();

        assert_eq!(*val, "post_handler");
        assert_eq!(path.get("id").unwrap(), "42");
    }

    #[test]
    fn recognize_fn_rejects_malformed_request_path() {
        let mut builder = Router::<&'static str, &'static str>::build();
        *builder.path("/users/{id:[0-9]+}", "get_user").2 = "GET";
        let router = builder.finish();

        let mut malformed_path = Path::new("/users/not-a-number");
        assert!(router
            .recognize_fn(&mut malformed_path, |_, method| *method == "GET")
            .is_none());

        let mut malformed_path2 = Path::new("/users/42/extra/garbage");
        assert!(router
            .recognize_fn(&mut malformed_path2, |_, method| *method == "GET")
            .is_none());
    }

    #[test]
    fn recognize_mut_fn_returns_mutable_values() {
        let mut builder = Router::<u8, bool>::build();
        let (resource, _, context) = builder.prefix("/prefix", 2);
        resource.set_id(7);
        *context = true;
        let mut router = builder.finish();

        let mut path = Path::new("/prefix/child");
        let (value, id) = router
            .recognize_mut_fn(&mut path, |_, allowed| *allowed)
            .unwrap();
        *value = 9;
        assert_eq!(id, ResourceId(7));
        assert_eq!(path.unprocessed(), "/child");

        let mut path = Path::new("/prefix/child");
        let (value, _) = router.recognize(&mut path).unwrap();
        assert_eq!(*value, 9);
    }

    #[test]
    fn matching_routes_yields_only_path_matches_in_order() {
        let mut builder = Router::<&'static str, &'static str>::build();
        *builder.path("/items", "get_items").2 = "GET";
        *builder.path("/other", "post_other").2 = "POST";
        *builder.prefix("/items", "prefix_items").2 = "DELETE";
        let router = builder.finish();

        let matches: Vec<_> = router
            .matching_routes("/items")
            .map(|(_, val, ctx)| (*val, *ctx))
            .collect();
        assert_eq!(matches, [("get_items", "GET"), ("prefix_items", "DELETE")]);
        assert_eq!(router.matching_routes("/missing").count(), 0);
    }
}
