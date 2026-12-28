import { FC, useState } from 'react';
import Highlight from 'react-highlight';
import 'highlight.js/styles/a11y-dark.css';
import { PlatformsDropdown } from './PlatformsDropdown';

export const Home: FC = () => {
    const [platform, setPlatform] = useState<string>();
    // Scheme, host and port that this page was loaded from.
    const { origin } = window.location;

    return <div className='d-flex flex-column justify-content-start px-5'>
        <h3 className='my-4 text-center'>Welcome to Crates Registry</h3>
        <h5 className='text-start'>Configure your Rustup:</h5>
        <div className='w-100'>
            <Highlight className='text-start shell-session'>
                {
                    `echo "export RUSTUP_DIST_SERVER=${origin}" >> ~/.bashrc
echo "export RUSTUP_UPDATE_ROOT=${origin}/rustup" >> ~/.bashrc
source ~/.bashrc`
                }
            </Highlight>
        </div>
        <h5 className='text-start'>Configure your Cargo:</h5>
        <div className='w-100'>
            <p className='text-start'>
                Add this to <code>~/.cargo/config.toml</code>. Create the folder and file if needed. If the file
                already has a <code>[source.crates-io]</code> table, replace that table and the source it points to
                instead of adding a second one. If there is an older <code>~/.cargo/config</code>, move its settings
                to <code>config.toml</code> and delete it, because Cargo prefers the old file.
            </p>
            <Highlight className='text-start toml'>
                {
                    `[source.crates-registry]
registry = "${origin}/git/index"

[source.crates-registry-sparse]
registry = "sparse+${origin}/index/"

[source.crates-io]
# To use the sparse index (Cargo 1.68 or newer), change this to "crates-registry-sparse".
replace-with = "crates-registry"
`
                }
            </Highlight>
        </div>
        <h5 className='text-start'>Run rustup-init:</h5>
        <div>
            <PlatformsDropdown onSelectPlatform={(platform) => setPlatform(platform)} />
            <Highlight className='text-start shell-session'>
                {
                    `wget ${origin}/rustup/dist/${platform ? platform : '(replace with selected platform)'}/rustup-init
chmod +x rustup-init
./rustup-init
`
                }
            </Highlight>
        </div>

    </div>
}