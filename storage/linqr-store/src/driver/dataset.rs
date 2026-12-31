use super::*;

// ============================================================================
// `Db<'a, D>`
// ============================================================================

/// Database handle shell wrapping a concrete driver `D` and dispensing [`Dataset`] / [`Table`] /
/// [`Collection`] handles.
pub struct Db<'a, D> {
    driver: D,
    _lt: PhantomData<&'a ()>,
}

impl<D: Clone> Clone for Db<'_, D> {
    fn clone(&self) -> Self {
        Self {
            driver: self.driver.clone(),
            _lt: PhantomData,
        }
    }
}

impl<D: fmt::Debug> fmt::Debug for Db<'_, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Db").field("driver", &self.driver).finish()
    }
}

impl<D> Deref for Db<'_, D> {
    type Target = D;

    fn deref(&self) -> &Self::Target {
        &self.driver
    }
}

impl<D> Db<'_, D> {
    /// Wraps a concrete storage driver in a [`Db`] handle.
    pub fn new(driver: D) -> Self {
        Self {
            driver,
            _lt: PhantomData,
        }
    }

    /// Returns a shared reference to the underlying storage driver.
    pub fn driver(&self) -> &D {
        &self.driver
    }

    /// Unwraps this handle and returns the underlying storage driver.
    pub fn into_driver(self) -> D {
        self.driver
    }
}

impl<'a, D: DriverBase> Db<'a, D> {
    /// Opens a [`Dataset`] for entity `T` using the driver's default relation name.
    pub fn dataset<T: Queryable>(&self) -> Dataset<'a, D, T> {
        Dataset::new(self.driver.clone())
    }

    /// Opens a [`Dataset`] for entity `T` bound to an explicit relation name.
    pub fn dataset_named<T: Queryable>(&self, name: impl Into<String>) -> Dataset<'a, D, T> {
        Dataset::named(self.driver.clone(), name)
    }

    /// Opens a relational [`Table`] for entity `T` using the driver's default table name.
    pub fn table<T: Queryable>(&self) -> Table<'a, D, T> {
        self.dataset()
    }

    /// Opens a relational [`Table`] for entity `T` bound to an explicit table name.
    pub fn table_named<T: Queryable>(&self, name: impl Into<String>) -> Table<'a, D, T> {
        self.dataset_named(name)
    }

    /// Opens a document [`Collection`] for entity `T` using the driver's default collection name.
    pub fn collection<T: Queryable>(&self) -> Collection<'a, D, T> {
        self.dataset()
    }

    /// Opens a document [`Collection`] for entity `T` bound to an explicit collection name.
    pub fn collection_named<T: Queryable>(&self, name: impl Into<String>) -> Collection<'a, D, T> {
        self.dataset_named(name)
    }
}

// ============================================================================
// `Dataset<'a, D, T, Access>`, `Table`, `Collection`, `ScopedTable`, `ScopedCollection`
// ============================================================================

/// Access-state marker for an unrestricted [`Dataset`] handle (exposes `.driver()` and `.with_name(..)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Open;

/// Access-state marker for a scoped [`Dataset`] handle. Irreversibly hides `.driver()` and `.with_name(..)`
/// so a mandatory row scope cannot be bypassed through the underlying driver or by retargeting the relation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sealed;

/// Access marker for a relationship-filtered (`with` / `without`) dataset.
/// Prevents attaching mandatory row scopes or boundary permits mid-pipeline after user stages.
#[doc(hidden)]
pub struct Related;

/// Access marker for an internal by-value owned runnable handle derived from a [`ScopedDataset`].
#[doc(hidden)]
pub struct OwnedSealed;

/// A handle the engine derives from a table for an intermediate pipeline step (`Related`, `OwnedSealed`).
/// Open tables and `Sealed` (`ScopedDataset`) handles intentionally do NOT implement `DerivedAccess`;
/// instead `&Dataset` implements `LinqSource` so querying a `Table` or `ScopedTable` never consumes it.
#[doc(hidden)]
pub trait DerivedAccess {}
impl DerivedAccess for OwnedSealed {}
impl DerivedAccess for Related {}

#[doc(hidden)]
pub trait ScopableAccess {}
impl ScopableAccess for Open {}
impl ScopableAccess for Sealed {}

type DatasetPhantom<'a, D, T, Access> = PhantomData<fn() -> (&'a (), D, T, Access)>;

/// Universal table or collection handle. The input selects how to lower the
/// relation, while the access marker determines whether it can be retargeted.
/// Only open tables expose their driver. Scoped predicates precede all user stages.
pub struct Dataset<'a, D, T, Access = Open, I = StoreJoin<'a, D>> {
    pub(super) input: I,
    _entity: DatasetPhantom<'a, D, T, Access>,
}

impl<'a, D, T, A, I> Dataset<'a, D, T, A, I> {
    fn bind(input: I) -> Self {
        Self {
            input,
            _entity: PhantomData,
        }
    }
}

impl<D, T, A, I: Clone> Clone for Dataset<'_, D, T, A, I> {
    fn clone(&self) -> Self {
        Self::bind(self.input.clone())
    }
}

/// Alias of [`Dataset`] for relational adapters.
pub type Table<'a, D, T, Access = Open> = Dataset<'a, D, T, Access>;
/// Alias of [`Dataset`] for document adapters.
pub type Collection<'a, D, T, Access = Open> = Dataset<'a, D, T, Access>;
/// Alias of a capability-sealed [`Dataset`].
pub type ScopedDataset<'a, D, T> = Dataset<'a, D, T, Sealed>;
/// Alias of a capability-sealed relational [`Table`].
pub type ScopedTable<'a, D, T> = Dataset<'a, D, T, Sealed>;
/// Alias of a capability-sealed document [`Collection`].
pub type ScopedCollection<'a, D, T> = Dataset<'a, D, T, Sealed>;

impl<D: fmt::Debug, T: Queryable, Access> fmt::Debug for Dataset<'_, D, T, Access> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dataset")
            .field("driver", &self.input.driver)
            .field("name", &self.input.relation.meta().name)
            .field("scoped", &self.input.relation.has_scope())
            .finish()
    }
}

impl<D, T: Queryable> Dataset<'_, D, T, Open> {
    /// Creates an open [`Dataset`] for entity `T` using the driver's default relation name.
    pub fn new(driver: D) -> Self
    where
        D: DriverBase,
        T: Queryable,
    {
        let name = driver.default_relation_name(T::schema());
        Self::named(driver, name)
    }

    /// Creates an open [`Dataset`] for entity `T` bound to an explicit relation name.
    pub fn named(driver: D, name: impl Into<String>) -> Self {
        Self::bind(StoreJoin {
            driver,
            relation: Arc::new(StorageRelation::from_table::<T>(
                Binding::new(name.into()),
                None,
            )),
            cross_database: false,
            _lt: PhantomData,
        })
    }

    /// Retain secondary sort keys and refuse seeks that rely on unique entity keys.
    /// A complete group key still identifies each group.
    pub fn without_unique_keys(mut self) -> Self {
        self.input.relation =
            Arc::new(Arc::unwrap_or_clone(self.input.relation).without_unique_keys());
        self
    }

    /// Returns a handle targeting the given relation name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        let relation = StorageRelation::from_table::<T>(Binding::new(name.into()), None);
        self.input.relation = Arc::new(if self.input.relation.has_unique_keys() {
            relation
        } else {
            relation.without_unique_keys()
        });
        self
    }

    /// Verify the live columns, nullability, collation and key on this mapping.
    pub fn verify(&self) -> D::Verification
    where
        D: VerifySchema,
    {
        self.input
            .driver
            .clone()
            .verify_schema(T::schema(), self.input.relation.meta().name.clone())
    }

    /// Returns a shared reference to the underlying storage driver.
    pub fn driver(&self) -> &D {
        &self.input.driver
    }
}

impl<'a, D, T: Queryable, Access> Dataset<'a, D, T, Access> {
    /// Returns the mapped table or collection name for this dataset.
    pub fn name(&self) -> &str {
        &self.input.relation.meta().name
    }
}

impl<'a, D: SplitDriver, T: Queryable, A: ScopableAccess> Dataset<'a, D, T, A> {
    /// Permit local completion over at most `max_candidates` native rows per
    /// execution. Fully native queries keep their original execution path.
    /// The new handle retains this table's binding and sealed scope.
    pub fn locally(&self, max_candidates: usize) -> Dataset<'a, Local<D>, T, A> {
        Dataset::bind(StoreJoin {
            driver: Local::new(self.input.driver.clone(), max_candidates),
            relation: self.input.relation.clone(),
            cross_database: self.input.cross_database,
            _lt: PhantomData,
        })
    }
}

impl<'a, D: DriverBase, T: Queryable, A: ScopableAccess> ScopeExt for &Dataset<'a, D, T, A> {
    type Scoped = ScopedDataset<'a, D, T>;

    fn seal(self, filter: &Rule<T>) -> Self::Scoped {
        ScopedDataset::bind(self.input.clone()).narrow(filter)
    }
}

impl<'a, D: DriverBase, T: Queryable> NarrowScope for ScopedDataset<'a, D, T> {
    type Entity = T;
    type OwnedSource = Dataset<'a, D, T, OwnedSealed>;

    fn narrow(mut self, filter: &Rule<T>) -> Self {
        Arc::make_mut(&mut self.input.relation).push_mandatory_scope(filter);
        self
    }

    fn into_owned_source(self) -> Self::OwnedSource {
        Dataset::bind(self.input)
    }
}

impl<'a, D: DriverBase, T: Queryable> ReusableScope for ScopedDataset<'a, D, T> {
    type Family = D::Family;
    type Borrowed<'r>
        = &'r Self
    where
        Self: 'r;

    fn borrow_source(&self) -> &Self {
        self
    }
}

// ============================================================================
// Multi-relation joins (`StoreJoin`, `RelatedDataset`, `JoinedSource`)
// ============================================================================

// Travels with the name, so pruning a semi-join also discards its requirements.
#[derive(Clone)]
pub(super) struct Binding {
    pub name: String,
    pub seek: Option<Result<&'static Schema, &'static str>>,
}

impl Binding {
    fn new(name: String) -> Self {
        Self { name, seek: None }
    }
}

/// Join and semi-join leaf carrying the driver handle and lowered [`StorageRelation`].
pub struct StoreJoin<'a, D> {
    pub(super) driver: D,
    pub(super) relation: Arc<StorageRelation<Binding>>,
    pub(super) cross_database: bool,
    _lt: PhantomData<&'a ()>,
}

impl<D: Clone> Clone for StoreJoin<'_, D> {
    fn clone(&self) -> Self {
        Self {
            driver: self.driver.clone(),
            relation: self.relation.clone(),
            cross_database: self.cross_database,
            _lt: PhantomData,
        }
    }
}

/// Multi-relation joined source returned by [`StoreJoin`].
pub type StoreJoinedSource<'a, D, Shape> =
    Dataset<'a, D, Shape, Related, JoinTree<StoreJoin<'a, D>>>;

impl<'a, D, Shape> StoreJoinedSource<'a, D, Shape> {
    /// Returns the underlying join tree describing the joined relations.
    pub fn tree(&self) -> &JoinTree<StoreJoin<'a, D>> {
        &self.input
    }
}

impl<'a, D: DriverBase, Shape: Queryable> JoinedTreeSource for StoreJoinedSource<'a, D, Shape> {
    type Backend = StoreJoin<'a, D>;
    fn join_tree(&self) -> Option<&JoinTree<Self::Backend>> {
        Some(self.tree())
    }
}

impl<'a, D: DriverBase> JoinBackend for StoreJoin<'a, D> {
    type Family = D::Family;
    type Source<Shape: Queryable> = StoreJoinedSource<'a, D, Shape>;

    fn into_source<Shape: Queryable>(tree: JoinTree<Self>) -> Self::Source<Shape> {
        StoreJoinedSource::bind(tree)
    }
}

/// Semi-joined (`.with(..)` / `.without(..)`) query source preserving
/// the left entity `T`.
pub type RelatedDataset<'a, D, T> = Dataset<'a, D, T, Related, StoreJoin<'a, D>>;

impl<'a, D: DriverBase, S> RelationshipBackend<S> for StoreJoin<'a, D>
where
    S: JoinSource<Backend = Self>,
{
    type Filtered = RelatedDataset<'a, D, S::Entity>;

    fn related(
        left: S,
        plan: LogicalPlan<S::Entity>,
        right: Self,
        on: Result<JoinExpression, EvalError>,
        presence: bool,
    ) -> Self::Filtered {
        let left_leaf = left.join_leaf(plan);
        let cross_database = left_leaf.cross_database
            || right.cross_database
            || !left_leaf.driver.same_database(&right.driver);
        RelatedDataset::bind(StoreJoin {
            driver: left_leaf.driver,
            relation: Arc::new(Arc::unwrap_or_clone(left_leaf.relation).with_semi_join(
                Arc::unwrap_or_clone(right.relation),
                on,
                presence,
            )),
            cross_database,
            _lt: PhantomData,
        })
    }
}
